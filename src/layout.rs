//! Deterministic squarified treemap geometry, shared tile buffer and versioning.
//!
//! This module is pure geometry: no GPUI, no I/O. A single [`LayoutSnapshot`]
//! stores the tile rectangles used both by rendering and by hit-testing.

use std::collections::HashMap;

use crate::scan::ScanId;
use crate::tree::NodeId;

/// Performance target for the prototype (2 000 tiles). This is a hypothesis to
/// measure, not a measured result.
pub const TILE_TARGET: usize = 2000;

/// Identifies the inputs a layout was computed from.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct LayoutKey {
    pub generation: ScanId,
    pub data_revision: u64,
    pub folder: NodeId,
    pub filter_revision: u64,
    pub width_bits: u32,
    pub height_bits: u32,
    pub scale_bits: u32,
}

impl LayoutKey {
    pub fn new(
        generation: ScanId,
        data_revision: u64,
        folder: NodeId,
        filter_revision: u64,
        width: f32,
        height: f32,
        scale: f32,
    ) -> Self {
        Self {
            generation,
            data_revision,
            folder,
            filter_revision,
            width_bits: width.to_bits(),
            height_bits: height.to_bits(),
            scale_bits: scale.to_bits(),
        }
    }

    pub fn width(self) -> f32 {
        f32::from_bits(self.width_bits)
    }

    pub fn height(self) -> f32 {
        f32::from_bits(self.height_bits)
    }

    #[allow(dead_code)] // Part of the layout API used by tests.
    pub fn scale(self) -> f32 {
        f32::from_bits(self.scale_bits)
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    /// Half-open containment: x <= px < x + w and y <= py < y + h.
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum TileId {
    Node(NodeId),
    Other,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Tile {
    pub id: TileId,
    pub rect: Rect,
}

/// One input entry for the layout: a child of the active folder with its known
/// logical bytes (weight must be > 0 to be drawn) and its lossless UTF-16 name.
#[derive(Clone, Copy)]
pub struct LayoutInput<'a> {
    pub id: NodeId,
    pub bytes: u128,
    pub name: &'a [u16],
}

/// Members hidden inside the "Pozostałe" tile, in layout order.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct OtherGroup {
    /// Empty when the caller had already summed the group.
    pub members: Vec<NodeId>,
    pub count: usize,
    pub known_bytes: u128,
}

impl OtherGroup {
    pub fn len(&self) -> usize {
        self.count
    }

    #[allow(dead_code)] // Part of the layout API used by tests.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
}

/// Immutable layout for one key. `tiles` is the single shared rectangle buffer
/// used by both rendering and hit-testing.
#[derive(Clone, PartialEq, Debug)]
pub struct LayoutSnapshot {
    key: LayoutKey,
    tiles: Vec<Tile>,
    other: Option<OtherGroup>,
    selected: Option<NodeId>,
}

impl LayoutSnapshot {
    #[allow(dead_code)] // Part of the layout API used by tests.
    pub fn key(&self) -> LayoutKey {
        self.key
    }

    pub fn tiles(&self) -> &[Tile] {
        &self.tiles
    }

    pub fn other(&self) -> Option<&OtherGroup> {
        self.other.as_ref()
    }

    #[allow(dead_code)] // Part of the layout API used by tests.
    pub fn selected(&self) -> Option<NodeId> {
        self.selected
    }

    /// Returns a copy with a new selection; key and tiles are unchanged.
    #[allow(dead_code)] // Part of the layout API used by tests.
    pub fn with_selected(&self, selected: Option<NodeId>) -> Self {
        let mut copy = self.clone();
        copy.selected = selected;
        copy
    }

    /// Hit-tests the single tile buffer. Points outside all tiles return None.
    /// A point on an internal tile edge belongs to exactly one tile.
    #[allow(dead_code)] // Part of the layout API used by tests.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<TileId> {
        self.tiles
            .iter()
            .find(|tile| tile.rect.contains(x, y))
            .map(|tile| tile.id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutConfig {
    pub max_tiles: usize,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            max_tiles: TILE_TARGET,
        }
    }
}

/// Deterministic input order: weight desc, then raw UTF-16 name asc, then id asc.
fn compare_layout_inputs(a: &LayoutInput<'_>, b: &LayoutInput<'_>) -> std::cmp::Ordering {
    b.bytes
        .cmp(&a.bytes)
        .then_with(|| a.name.cmp(b.name))
        .then_with(|| a.id.cmp(&b.id))
}

/// Computes the layout of `items` in the origin-anchored area of `key.width() x key.height()`.
/// Deterministic: independent of input order (sorting: weight desc, then raw UTF-16
/// name asc, then NodeId asc). Items with weight 0 are ignored (the list keeps them).
/// When the positive items exceed `config.max_tiles`, the top `max_tiles - 1` keep
/// individual tiles and the rest are combined into one `TileId::Other` tile with
/// `OtherGroup`. Non-positive or non-finite viewport yields an empty tile list.
/// `config.max_tiles` is clamped to at least 1.
pub fn compute_layout(
    key: LayoutKey,
    items: &[LayoutInput<'_>],
    config: LayoutConfig,
    selected: Option<NodeId>,
) -> LayoutSnapshot {
    let max_tiles = config.max_tiles.max(1);
    let mut positive: Vec<&LayoutInput<'_>> = Vec::with_capacity(items.len());
    positive.extend(items.iter().filter(|item| item.bytes > 0));

    let mut entries: Vec<(TileId, f64)> = Vec::with_capacity(positive.len().min(max_tiles));
    let mut other = None;
    if positive.len() > max_tiles {
        let visible = max_tiles - 1;
        // Only the visible prefix and the member list need deterministic ordering;
        // partition first so both sorts cover disjoint slices.
        if visible > 0 {
            positive.select_nth_unstable_by(visible - 1, |a, b| compare_layout_inputs(a, b));
            positive[..visible].sort_by(|a, b| compare_layout_inputs(a, b));
        }
        positive[visible..].sort_by(|a, b| compare_layout_inputs(a, b));
        for item in &positive[..visible] {
            entries.push((TileId::Node(item.id), item.bytes as f64));
        }
        let mut members = Vec::with_capacity(positive.len() - visible);
        let mut known_bytes: u128 = 0;
        for item in &positive[visible..] {
            members.push(item.id);
            known_bytes = known_bytes.saturating_add(item.bytes);
        }
        entries.push((TileId::Other, known_bytes as f64));
        other = Some(OtherGroup {
            count: members.len(),
            members,
            known_bytes,
        });
    } else {
        positive.sort_by(|a, b| compare_layout_inputs(a, b));
        for item in &positive {
            entries.push((TileId::Node(item.id), item.bytes as f64));
        }
    }

    place(key, &entries, other, selected)
}

/// Assigns rectangles to ranked entries.
fn place(
    key: LayoutKey,
    entries: &[(TileId, f64)],
    other: Option<OtherGroup>,
    selected: Option<NodeId>,
) -> LayoutSnapshot {
    let width = key.width();
    let height = key.height();
    let tiles = if width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0 {
        squarify(
            entries,
            Rect {
                x: 0.0,
                y: 0.0,
                w: width,
                h: height,
            },
        )
    } else {
        Vec::new()
    };

    LayoutSnapshot {
        key,
        tiles,
        other,
        selected,
    }
}

/// Lays out the members of the `Other` group inside the `Other` tile's rectangle,
/// recovering their rectangles through the member list. Returns empty when there is
/// no Other tile or no member has a positive weight. Each returned tile has `TileId::Node`.
#[allow(dead_code)] // Part of the layout API used by tests.
pub fn expand_other(snapshot: &LayoutSnapshot, items: &[LayoutInput<'_>]) -> Vec<Tile> {
    let Some(other) = snapshot.other() else {
        return Vec::new();
    };
    let Some(other_tile) = snapshot
        .tiles()
        .iter()
        .find(|tile| tile.id == TileId::Other)
    else {
        return Vec::new();
    };

    // Only the members of the hidden group need a lookup; scanning every item into
    // a hash map would touch the whole folder for a typically small group.
    let mut by_id: HashMap<NodeId, Option<&LayoutInput<'_>>> =
        HashMap::with_capacity(other.members.len());
    for &member in &other.members {
        by_id.entry(member).or_insert(None);
    }
    for item in items {
        if let Some(slot) = by_id.get_mut(&item.id)
            && slot.is_none()
        {
            *slot = Some(item);
        }
    }
    let mut members: Vec<&LayoutInput<'_>> = Vec::with_capacity(other.members.len());
    for &member in &other.members {
        if let Some(item) = by_id.get(&member).copied().flatten()
            && item.bytes > 0
        {
            members.push(item);
        }
    }
    members.sort_by(|a, b| compare_layout_inputs(a, b));

    let entries: Vec<(TileId, f64)> = members
        .into_iter()
        .map(|item| (TileId::Node(item.id), item.bytes as f64))
        .collect();
    squarify(&entries, other_tile.rect)
}

/// Maximum number of children fetched for one directory during nesting (the
/// largest by weight).
pub const NESTED_MAX_CHILDREN: usize = 320;

/// Parameters for the nested layout.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NestedConfig {
    /// Total tile budget across all nesting levels (defaults to [`TILE_TARGET`]).
    pub max_tiles: usize,
    /// Deepest level below the top level (default 3: levels 0, 1, 2 and 3).
    pub max_depth: u8,
    /// Maximum number of top-level tiles before the rest becomes `Other` (default 600).
    pub top_level_max: usize,
    /// Minimum tile width for a directory to be subdivided (default 120).
    pub min_subdivide_width: f32,
    /// Minimum tile height for a directory to be subdivided (default 84).
    pub min_subdivide_height: f32,
    /// Inner margin around children at the smallest tiles (default 3).
    pub child_padding: f32,
    /// Header bar above children inside the smallest tiles (default 14).
    pub header_height: f32,
    /// Adaptive chrome upper bounds reached at large tiles (defaults 8 and 34).
    pub max_child_padding: f32,
    pub max_header_height: f32,
    /// Minimum number of positive-weight children needed to subdivide (default 2).
    pub min_children: usize,
    /// A single positive child still subdivides when the parent area reaches this (default 12000).
    pub single_child_min_area: f32,
}

impl Default for NestedConfig {
    fn default() -> Self {
        Self {
            max_tiles: TILE_TARGET,
            max_depth: 3,
            top_level_max: 600,
            min_subdivide_width: 120.0,
            min_subdivide_height: 84.0,
            child_padding: 3.0,
            header_height: 14.0,
            max_child_padding: 8.0,
            max_header_height: 34.0,
            min_children: 2,
            single_child_min_area: 12000.0,
        }
    }
}

/// Input node for the nested layout (without its own children; the callback
/// supplies those lazily).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NestedItem {
    pub id: NodeId,
    pub bytes: u128,
    pub name: Vec<u16>,
    pub is_dir: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct NestedTile {
    pub id: TileId,
    pub rect: Rect,
    /// 0 = children of the active folder; 1 = children of a level-0 directory;
    /// at most `max_depth`.
    pub depth: u8,
}

/// Immutable nested layout; `tiles` is the shared render and hit-test buffer.
/// Tiles are ordered so every parent precedes its descendants and siblings
/// follow layout order; all top-level tiles form the leading slice.
#[derive(Clone, PartialEq, Debug)]
pub struct NestedSnapshot {
    key: LayoutKey,
    tiles: Vec<NestedTile>,
    top_count: usize,
    other: Option<OtherGroup>,
    selected: Option<NodeId>,
}

impl NestedSnapshot {
    pub fn key(&self) -> LayoutKey {
        self.key
    }

    pub fn tiles(&self) -> &[NestedTile] {
        &self.tiles
    }

    /// Level-0 tiles in layout order.
    pub fn top_level(&self) -> &[NestedTile] {
        &self.tiles[..self.top_count]
    }

    pub fn other(&self) -> Option<&OtherGroup> {
        self.other.as_ref()
    }

    pub fn selected(&self) -> Option<NodeId> {
        self.selected
    }

    /// Returns a copy with a new selection; key and tiles are unchanged.
    #[allow(dead_code)] // Part of the layout API used by tests.
    pub fn with_selected(&self, selected: Option<NodeId>) -> Self {
        let mut copy = self.clone();
        copy.selected = selected;
        copy
    }

    /// Returns the deepest tile containing the point (half-open [`Rect::contains`]).
    /// Ties at equal depth keep the first tile in `tiles` order. Points outside
    /// every tile return `None`.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<TileId> {
        let mut best: Option<NestedTile> = None;
        for &tile in &self.tiles {
            if !tile.rect.contains(x, y) {
                continue;
            }
            let replace = match best {
                None => true,
                Some(current) => tile.depth > current.depth,
            };
            if replace {
                best = Some(tile);
            }
        }
        best.map(|tile| tile.id)
    }
}

/// Borrowed input node for the nested layout; the top-level list can point
/// into the tree's name arena without copying every name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NestedItemRef<'a> {
    pub id: NodeId,
    pub bytes: u128,
    pub name: &'a [u16],
    pub is_dir: bool,
}

/// Shared access to an input node, implemented for owned and borrowed items.
trait NestedItemLike {
    fn id(&self) -> NodeId;
    fn bytes(&self) -> u128;
    fn name(&self) -> &[u16];
    fn is_dir(&self) -> bool;
}

impl NestedItemLike for NestedItem {
    fn id(&self) -> NodeId {
        self.id
    }

    fn bytes(&self) -> u128 {
        self.bytes
    }

    fn name(&self) -> &[u16] {
        &self.name
    }

    fn is_dir(&self) -> bool {
        self.is_dir
    }
}

impl NestedItemLike for NestedItemRef<'_> {
    fn id(&self) -> NodeId {
        self.id
    }

    fn bytes(&self) -> u128 {
        self.bytes
    }

    fn name(&self) -> &[u16] {
        self.name
    }

    fn is_dir(&self) -> bool {
        self.is_dir
    }
}

/// Returned by a child-count callback that does not know the count; the
/// budget preflight is skipped for that directory.
const UNKNOWN_CHILD_COUNT: usize = usize::MAX;

/// Computes the nested layout in the origin-anchored area of
/// `key.width() x key.height()`. The top level follows the same rules as
/// [`compute_layout`]; directory tiles that are large enough and have a
/// remaining budget fetch their children through `children_of` (only when the
/// tile is actually going to be divided) and recurse up to `config.max_depth`.
/// The result is deterministic regardless of input order.
#[allow(dead_code)] // Part of the layout API used by tests.
pub fn compute_nested_layout<F>(
    key: LayoutKey,
    items: &[NestedItem],
    config: NestedConfig,
    selected: Option<NodeId>,
    children_of: &mut F,
) -> NestedSnapshot
where
    F: FnMut(NodeId) -> Vec<NestedItem>,
{
    compute_nested_layout_with_count(key, items, config, selected, children_of, &mut |_| {
        UNKNOWN_CHILD_COUNT
    })
}

/// Like [`compute_nested_layout`], but asks `count_positive` how many
/// positive-weight children a directory has before calling `children_of` when
/// the remaining tile budget is below [`NESTED_MAX_CHILDREN`]. A directory with
/// more children than the remaining budget can never be subdivided, so the
/// expensive children fetch is skipped. `count_positive` must return the count
/// `children_of` would yield before the [`NESTED_MAX_CHILDREN`] cap, or
/// `usize::MAX` when unknown (disabling the preflight). The resulting layout is
/// identical either way.
#[allow(dead_code)] // Part of the layout API used by tests.
pub fn compute_nested_layout_with_count<F, C>(
    key: LayoutKey,
    items: &[NestedItem],
    config: NestedConfig,
    selected: Option<NodeId>,
    children_of: &mut F,
    count_positive: &mut C,
) -> NestedSnapshot
where
    F: FnMut(NodeId) -> Vec<NestedItem>,
    C: FnMut(NodeId) -> usize,
{
    compute_nested_layout_generic(
        key,
        items,
        None,
        config,
        selected,
        children_of,
        count_positive,
    )
}

/// Borrowed-item variant of [`compute_nested_layout`].
#[allow(dead_code)] // Part of the layout API used by tests.
pub fn compute_nested_layout_borrowed<F>(
    key: LayoutKey,
    items: &[NestedItemRef<'_>],
    config: NestedConfig,
    selected: Option<NodeId>,
    children_of: &mut F,
) -> NestedSnapshot
where
    F: FnMut(NodeId) -> Vec<NestedItem>,
{
    compute_nested_layout_borrowed_with_count(
        key,
        items,
        config,
        selected,
        children_of,
        &mut |_| UNKNOWN_CHILD_COUNT,
    )
}

/// Borrowed-item variant of [`compute_nested_layout_with_count`].
#[allow(dead_code)] // Part of the layout API used by tests.
pub fn compute_nested_layout_borrowed_with_count<F, C>(
    key: LayoutKey,
    items: &[NestedItemRef<'_>],
    config: NestedConfig,
    selected: Option<NodeId>,
    children_of: &mut F,
    count_positive: &mut C,
) -> NestedSnapshot
where
    F: FnMut(NodeId) -> Vec<NestedItem>,
    C: FnMut(NodeId) -> usize,
{
    compute_nested_layout_generic(
        key,
        items,
        None,
        config,
        selected,
        children_of,
        count_positive,
    )
}

/// Layout of a top level that the caller has already cut down. `items` are the
/// largest entries with a positive size, at most the configured number of tiles,
/// and `rest` sums the others.
pub fn compute_ranked_layout<'n, F, C>(
    key: LayoutKey,
    items: &[NestedItemRef<'n>],
    rest: Option<OtherGroup>,
    config: NestedConfig,
    selected: Option<NodeId>,
    children_of: &mut F,
    count_positive: &mut C,
) -> NestedSnapshot
where
    F: FnMut(NodeId) -> Vec<NestedItemRef<'n>>,
    C: FnMut(NodeId) -> usize,
{
    compute_nested_layout_generic(
        key,
        items,
        rest,
        config,
        selected,
        children_of,
        count_positive,
    )
}

fn compute_nested_layout_generic<I, J, F, C>(
    key: LayoutKey,
    items: &[I],
    rest: Option<OtherGroup>,
    config: NestedConfig,
    selected: Option<NodeId>,
    children_of: &mut F,
    count_positive: &mut C,
) -> NestedSnapshot
where
    I: NestedItemLike,
    J: NestedItemLike,
    F: FnMut(NodeId) -> Vec<J>,
    C: FnMut(NodeId) -> usize,
{
    let width = key.width();
    let height = key.height();
    if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
        return NestedSnapshot {
            key,
            tiles: Vec::new(),
            top_count: 0,
            other: None,
            selected,
        };
    }

    let max_tiles = config.max_tiles.max(1);
    let top_level_max = config.top_level_max.min(max_tiles);
    let mut inputs: Vec<LayoutInput<'_>> = Vec::with_capacity(items.len());
    inputs.extend(items.iter().map(|item| LayoutInput {
        id: item.id(),
        bytes: item.bytes(),
        name: item.name(),
    }));
    let flat = match rest {
        Some(rest) => {
            inputs.sort_by(compare_layout_inputs);
            let mut entries: Vec<_> = inputs
                .iter()
                .map(|item| (TileId::Node(item.id), item.bytes as f64))
                .collect();
            entries.push((TileId::Other, rest.known_bytes as f64));
            place(key, &entries, Some(rest), selected)
        }
        None => compute_layout(
            key,
            &inputs,
            LayoutConfig {
                max_tiles: top_level_max,
            },
            selected,
        ),
    };
    let LayoutSnapshot {
        tiles: flat_tiles,
        other,
        ..
    } = flat;
    let initial_capacity = flat_tiles
        .len()
        .saturating_add(flat_tiles.len().min(NESTED_MAX_CHILDREN))
        .min(max_tiles);
    let mut tiles: Vec<NestedTile> = Vec::with_capacity(initial_capacity);
    tiles.extend(flat_tiles.into_iter().map(|tile| NestedTile {
        id: tile.id,
        rect: tile.rect,
        depth: 0,
    }));
    let top_count = tiles.len();

    if config.max_depth > 0 && tiles.len() < max_tiles && top_count > 0 {
        // Look up directory flags with a sorted vector instead of hash maps: the
        // top-level node set is small and the items are scanned once.
        let mut dirs: Vec<(NodeId, bool)> = Vec::with_capacity(top_count);
        for tile in &tiles[..top_count] {
            if let TileId::Node(id) = tile.id {
                dirs.push((id, false));
            }
        }
        dirs.sort_unstable_by_key(|&(id, _)| id);
        dirs.dedup_by_key(|(id, _)| *id);
        for item in items {
            if let Ok(position) = dirs.binary_search_by_key(&item.id(), |&(id, _)| id) {
                dirs[position].1 = item.is_dir();
            }
        }
        let mut builder = NestedBuilder {
            tiles: &mut tiles,
            max_tiles,
            config,
            children_of,
            count_positive,
        };
        for index in 0..top_count {
            let tile = builder.tiles[index];
            if let TileId::Node(id) = tile.id
                && dirs
                    .binary_search_by_key(&id, |&(dir_id, _)| dir_id)
                    .is_ok_and(|position| dirs[position].1)
            {
                builder.subdivide(tile, id);
            }
        }
    }

    NestedSnapshot {
        key,
        tiles,
        top_count,
        other,
        selected,
    }
}

struct NestedBuilder<'a, F, C> {
    tiles: &'a mut Vec<NestedTile>,
    max_tiles: usize,
    config: NestedConfig,
    children_of: &'a mut F,
    count_positive: &'a mut C,
}

impl<J, F, C> NestedBuilder<'_, F, C>
where
    J: NestedItemLike,
    F: FnMut(NodeId) -> Vec<J>,
    C: FnMut(NodeId) -> usize,
{
    fn subdivide(&mut self, parent: NestedTile, parent_id: NodeId) {
        if self.tiles.len() >= self.max_tiles {
            return;
        }
        if parent.depth >= self.config.max_depth {
            return;
        }
        let (min_width, min_height) = min_subdivide(&self.config, parent.depth);
        if !(parent.rect.w >= min_width && parent.rect.h >= min_height) {
            return;
        }
        let Some(inner) = nested_inner_rect(parent.rect, self.config) else {
            return;
        };
        let required = self.config.min_children.max(1);
        let single_ok = parent.rect.w * parent.rect.h >= self.config.single_child_min_area;
        let budget_required = if single_ok { 1 } else { required };
        if self.tiles.len().saturating_add(budget_required) > self.max_tiles {
            return;
        }
        // Preflight: with fewer remaining tiles than the per-directory cap, a
        // directory whose positive children exceed the remaining budget can
        // never be subdivided; skip the expensive children fetch.
        let remaining = self.max_tiles - self.tiles.len();
        if remaining < NESTED_MAX_CHILDREN {
            let available = (self.count_positive)(parent_id);
            if available != UNKNOWN_CHILD_COUNT && available > remaining {
                return;
            }
        }

        let mut children = (self.children_of)(parent_id);
        children.retain(|child| child.bytes() > 0);
        let compare = |a: &J, b: &J| {
            b.bytes()
                .cmp(&a.bytes())
                .then_with(|| a.name().cmp(b.name()))
                .then_with(|| a.id().cmp(&b.id()))
        };
        if children.len() > NESTED_MAX_CHILDREN {
            children.select_nth_unstable_by(NESTED_MAX_CHILDREN - 1, compare);
            children[..NESTED_MAX_CHILDREN].sort_by(compare);
            children.truncate(NESTED_MAX_CHILDREN);
        } else {
            children.sort_by(compare);
        }
        let count_ok = !children.is_empty()
            && (children.len() >= required || (children.len() == 1 && single_ok));
        if !count_ok || self.tiles.len().saturating_add(children.len()) > self.max_tiles {
            return;
        }

        let entries: Vec<(TileId, f64)> = children
            .iter()
            .map(|child| (TileId::Node(child.id()), child.bytes() as f64))
            .collect();
        let rects = squarify(&entries, inner);
        if rects.len() != children.len() {
            return;
        }

        let child_depth = parent.depth.saturating_add(1);
        let start = self.tiles.len();
        self.tiles.extend(
            children
                .iter()
                .zip(rects)
                .map(|(child, laid_out)| NestedTile {
                    id: TileId::Node(child.id()),
                    rect: laid_out.rect,
                    depth: child_depth,
                }),
        );
        let end = self.tiles.len();
        for offset in 0..(end - start) {
            let child = &children[offset];
            if child.is_dir() {
                let tile = self.tiles[start + offset];
                self.subdivide(tile, child.id());
            }
        }
    }
}

/// Adaptive chrome for a tile: padding and header grow with tile size.
pub(crate) fn chrome_for(rect: Rect, config: &NestedConfig) -> (f32, f32) {
    let scale = (rect.w.min(rect.h) / 120.0).clamp(1.0, 3.0);
    let pad = (config.child_padding * scale).clamp(config.child_padding, config.max_child_padding);
    let header =
        (config.header_height * scale).clamp(config.header_height, config.max_header_height);
    (pad, header)
}

/// Minimum parent size for subdividing at `depth`; deeper levels divide smaller tiles.
fn min_subdivide(config: &NestedConfig, depth: u8) -> (f32, f32) {
    let factor = match depth {
        0 => 1.0,
        1 => 0.8,
        2 => 0.55,
        _ => 0.55,
    };
    (
        config.min_subdivide_width * factor,
        config.min_subdivide_height * factor,
    )
}

fn nested_inner_rect(rect: Rect, config: NestedConfig) -> Option<Rect> {
    let (pad, header) = chrome_for(rect, &config);
    let pad = f64::from(pad);
    let header = f64::from(header);
    if !pad.is_finite() || !header.is_finite() || pad < 0.0 || header < 0.0 {
        return None;
    }
    let x0 = f64::from(rect.x) + pad;
    let y0 = f64::from(rect.y) + pad + header;
    let x1 = f64::from(rect.x) + f64::from(rect.w) - pad;
    let y1 = f64::from(rect.y) + f64::from(rect.h) - pad;
    if !x0.is_finite() || !y0.is_finite() || !x1.is_finite() || !y1.is_finite() {
        return None;
    }
    let inner = from_edges(x0, y0, x1, y1);
    if inner.w > 0.0 && inner.h > 0.0 && inner.w.is_finite() && inner.h.is_finite() {
        Some(inner)
    } else {
        None
    }
}

/// Store with the same versioning semantics as [`LayoutStore`], for
/// [`NestedSnapshot`].
#[derive(Default)]
pub struct NestedLayoutStore {
    snapshot: Option<NestedSnapshot>,
}

impl NestedLayoutStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Last accepted snapshot (may belong to an older key; callers must compare keys).
    pub fn current(&self) -> Option<&NestedSnapshot> {
        self.snapshot.as_ref()
    }

    /// True iff the store holds a snapshot computed for exactly `key`.
    pub fn is_current(&self, key: &LayoutKey) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.key == *key)
    }

    /// Tiles of the snapshot only if it matches `key` exactly; otherwise None.
    #[allow(dead_code)] // Part of the layout API used by tests.
    pub fn tiles(&self, key: &LayoutKey) -> Option<&[NestedTile]> {
        self.snapshot
            .as_ref()
            .filter(|snapshot| snapshot.key == *key)
            .map(NestedSnapshot::tiles)
    }

    /// Hit-test only against a snapshot matching `key` exactly; otherwise None.
    pub fn hit_test(&self, key: &LayoutKey, x: f32, y: f32) -> Option<TileId> {
        self.snapshot
            .as_ref()
            .filter(|snapshot| snapshot.key == *key)
            .and_then(|snapshot| snapshot.hit_test(x, y))
    }

    /// Accepts `snapshot` iff `snapshot.key() == *expected_key`.
    pub fn publish(&mut self, expected_key: &LayoutKey, snapshot: NestedSnapshot) -> bool {
        if snapshot.key() == *expected_key {
            self.snapshot = Some(snapshot);
            true
        } else {
            false
        }
    }

    /// Updates the selection stored in the current snapshot when its key matches.
    pub fn set_selected(&mut self, key: &LayoutKey, selected: Option<NodeId>) -> bool {
        if let Some(snapshot) = self.snapshot.as_mut()
            && snapshot.key == *key
        {
            snapshot.selected = selected;
            return true;
        }
        false
    }

    /// Drops the current snapshot.
    pub fn clear(&mut self) {
        self.snapshot = None;
    }
}

/// Holds the currently published snapshot for the view. One version serves both
/// rendering and hit-testing; stale snapshots are rejected.
#[derive(Default)]
pub struct LayoutStore {
    snapshot: Option<LayoutSnapshot>,
}

#[allow(dead_code)] // Part of the flat layout API used by tests.
impl LayoutStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Last accepted snapshot (may belong to an older key; callers must compare keys).
    pub fn current(&self) -> Option<&LayoutSnapshot> {
        self.snapshot.as_ref()
    }

    /// True iff the store holds a snapshot computed for exactly `key`.
    pub fn is_current(&self, key: &LayoutKey) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.key == *key)
    }

    /// Tiles of the snapshot only if it matches `key` exactly; otherwise None.
    #[allow(dead_code)] // Part of the layout API used by tests.
    pub fn tiles(&self, key: &LayoutKey) -> Option<&[Tile]> {
        self.snapshot
            .as_ref()
            .filter(|snapshot| snapshot.key == *key)
            .map(LayoutSnapshot::tiles)
    }

    /// Hit-test only against a snapshot matching `key` exactly; otherwise None.
    pub fn hit_test(&self, key: &LayoutKey, x: f32, y: f32) -> Option<TileId> {
        self.snapshot
            .as_ref()
            .filter(|snapshot| snapshot.key == *key)
            .and_then(|snapshot| snapshot.hit_test(x, y))
    }

    /// Accepts `snapshot` iff `snapshot.key() == *expected_key` (the caller's live key).
    /// A stale layout (older generation, data revision, filter revision, folder or
    /// geometry) is rejected and not stored. Returns true when accepted.
    pub fn publish(&mut self, expected_key: &LayoutKey, snapshot: LayoutSnapshot) -> bool {
        if snapshot.key() == *expected_key {
            self.snapshot = Some(snapshot);
            true
        } else {
            false
        }
    }

    /// Updates the selection stored in the current snapshot when its key matches.
    pub fn set_selected(&mut self, key: &LayoutKey, selected: Option<NodeId>) -> bool {
        if let Some(snapshot) = self.snapshot.as_mut()
            && snapshot.key == *key
        {
            snapshot.selected = selected;
            return true;
        }
        false
    }

    /// Drops the current snapshot (e.g. when leaving the map view).
    pub fn clear(&mut self) {
        self.snapshot = None;
    }
}

/// Deterministic squarified layout (Bruls, Huizing, van Wijk) of weighted entries.
fn squarify(entries: &[(TileId, f64)], area: Rect) -> Vec<Tile> {
    if entries.is_empty() {
        return Vec::new();
    }
    let mut x = f64::from(area.x);
    let mut y = f64::from(area.y);
    let mut w = f64::from(area.w);
    let mut h = f64::from(area.h);
    if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0
    {
        return Vec::new();
    }
    let total_weight: f64 = entries.iter().map(|(_, weight)| *weight).sum();
    if !total_weight.is_finite() || total_weight <= 0.0 {
        return Vec::new();
    }

    let mut tiles = Vec::with_capacity(entries.len());
    let mut remaining_weight = total_weight;
    let mut start = 0;
    while start < entries.len() {
        if remaining_weight <= 0.0 || w <= 0.0 || h <= 0.0 {
            let x32 = to_f32(x);
            let y32 = to_f32(y);
            for entry in &entries[start..] {
                tiles.push(Tile {
                    id: entry.0,
                    rect: Rect {
                        x: x32,
                        y: y32,
                        w: 0.0,
                        h: 0.0,
                    },
                });
            }
            break;
        }

        let side = w.min(h);
        let remaining_area = w * h;
        let mut end = start + 1;
        let first_weight = entries[start].1;
        let mut row_weight = first_weight;
        let mut row_min_weight = if first_weight > 0.0 {
            first_weight
        } else {
            f64::INFINITY
        };
        let mut row_max_weight = if first_weight > 0.0 {
            first_weight
        } else {
            0.0
        };
        let mut best = row_worst(
            row_min_weight,
            row_max_weight,
            row_weight,
            remaining_area,
            remaining_weight,
            side,
        );
        while end < entries.len() {
            let weight = entries[end].1;
            let candidate_weight = row_weight + weight;
            let candidate_min = if weight > 0.0 {
                row_min_weight.min(weight)
            } else {
                row_min_weight
            };
            let candidate_max = if weight > 0.0 {
                row_max_weight.max(weight)
            } else {
                row_max_weight
            };
            let worst = row_worst(
                candidate_min,
                candidate_max,
                candidate_weight,
                remaining_area,
                remaining_weight,
                side,
            );
            if worst <= best {
                row_weight = candidate_weight;
                row_min_weight = candidate_min;
                row_max_weight = candidate_max;
                best = worst;
                end += 1;
            } else {
                break;
            }
        }

        let last_row = end == entries.len();
        if w >= h {
            let thickness = if last_row {
                w
            } else {
                (remaining_area * (row_weight / remaining_weight) / h).clamp(0.0, w)
            };
            let x0 = x;
            let x1 = x + thickness;
            let mut top = y;
            for (offset, entry) in entries[start..end].iter().enumerate() {
                let bottom = if start + offset + 1 == end {
                    y + h
                } else {
                    top + h * (entry.1 / row_weight)
                };
                tiles.push(Tile {
                    id: entry.0,
                    rect: from_edges(x0, top, x1, bottom),
                });
                top = bottom;
            }
            x = x1;
            w = (w - thickness).max(0.0);
        } else {
            let thickness = if last_row {
                h
            } else {
                (remaining_area * (row_weight / remaining_weight) / w).clamp(0.0, h)
            };
            let y0 = y;
            let y1 = y + thickness;
            let mut left = x;
            for (offset, entry) in entries[start..end].iter().enumerate() {
                let right = if start + offset + 1 == end {
                    x + w
                } else {
                    left + w * (entry.1 / row_weight)
                };
                tiles.push(Tile {
                    id: entry.0,
                    rect: from_edges(left, y0, right, y1),
                });
                left = right;
            }
            y = y1;
            h = (h - thickness).max(0.0);
        }
        remaining_weight = (remaining_weight - row_weight).max(0.0);
        start = end;
    }
    tiles
}

/// Worst aspect ratio of a candidate row laid along `side` of the remaining area.
/// The worst ratio is attained at the smallest weight (`thickness / length`) or
/// the largest weight (`length / thickness`), so no scan of the row is needed.
fn row_worst(
    min_weight: f64,
    max_weight: f64,
    row_weight: f64,
    remaining_area: f64,
    remaining_weight: f64,
    side: f64,
) -> f64 {
    if row_weight <= 0.0
        || remaining_weight <= 0.0
        || remaining_area <= 0.0
        || side <= 0.0
        || min_weight <= 0.0
        || max_weight <= 0.0
        || !min_weight.is_finite()
        || !max_weight.is_finite()
    {
        return f64::INFINITY;
    }
    let row_area = remaining_area * (row_weight / remaining_weight);
    let thickness = row_area / side;
    if !thickness.is_finite() || thickness <= 0.0 {
        return f64::INFINITY;
    }
    let min_length = side * (min_weight / row_weight);
    let max_length = side * (max_weight / row_weight);
    if !min_length.is_finite() || min_length <= 0.0 || !max_length.is_finite() || max_length <= 0.0
    {
        return f64::INFINITY;
    }
    (thickness / min_length).max(max_length / thickness)
}

fn to_f32(value: f64) -> f32 {
    let cast = value as f32;
    if cast.is_finite() { cast } else { 0.0 }
}

fn span(start: f32, end: f32) -> f32 {
    let distance = end - start;
    if !distance.is_finite() || distance <= 0.0 {
        return 0.0;
    }
    if start + distance < end {
        let widened = f32::from_bits(distance.to_bits() + 1);
        if widened.is_finite() {
            return widened;
        }
    }
    distance
}

fn from_edges(x0: f64, y0: f64, x1: f64, y1: f64) -> Rect {
    let x = to_f32(x0);
    let y = to_f32(y0);
    let right = to_f32(x1).max(x);
    let bottom = to_f32(y1).max(y);
    Rect {
        x,
        y,
        w: span(x, right),
        h: span(y, bottom),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::Tree;

    struct Fixture {
        tree: Tree,
        root: NodeId,
        names: Vec<Vec<u16>>,
        weights: Vec<u128>,
        ids: Vec<NodeId>,
    }

    impl Fixture {
        fn new(specs: &[(&str, u128)]) -> Self {
            let raw: Vec<(Vec<u16>, u128)> = specs
                .iter()
                .map(|(name, weight)| (wide(name), *weight))
                .collect();
            Self::from_raw(&raw)
        }

        fn from_raw(specs: &[(Vec<u16>, u128)]) -> Self {
            let mut tree = Tree::new();
            let root = tree.root();
            let mut names = Vec::new();
            let mut weights = Vec::new();
            let mut ids = Vec::new();
            for (name, weight) in specs {
                let stored = u64::try_from(*weight).unwrap_or(u64::MAX);
                let id = tree.add_file(root, name, Some(stored));
                ids.push(id);
                names.push(name.clone());
                weights.push(*weight);
            }
            Self {
                tree,
                root,
                names,
                weights,
                ids,
            }
        }

        fn inputs(&self) -> Vec<LayoutInput<'_>> {
            self.ids
                .iter()
                .enumerate()
                .map(|(index, &id)| LayoutInput {
                    id,
                    bytes: self.weights[index],
                    name: &self.names[index],
                })
                .collect()
        }

        fn key(&self, width: f32, height: f32, scale: f32) -> LayoutKey {
            LayoutKey::new(ScanId::next(), 0, self.root, 0, width, height, scale)
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn area_eps(width: f32, height: f32) -> f32 {
        (width.abs().max(height.abs()).max(1.0) * 1e-4).max(1e-3)
    }

    fn assert_geometry(tiles: &[Tile], area: Rect) {
        let eps = area_eps(area.w, area.h);
        for tile in tiles {
            let r = tile.rect;
            assert!(
                r.x.is_finite() && r.y.is_finite() && r.w.is_finite() && r.h.is_finite(),
                "non-finite rect {r:?}"
            );
            assert!(r.w >= 0.0 && r.h >= 0.0, "negative size {r:?}");
            assert!(
                r.x >= area.x - eps && r.y >= area.y - eps,
                "outside origin {r:?} in {area:?}"
            );
            assert!(
                r.x + r.w <= area.x + area.w + eps && r.y + r.h <= area.y + area.h + eps,
                "outside area {r:?} in {area:?}"
            );
        }
        for i in 0..tiles.len() {
            for j in (i + 1)..tiles.len() {
                let a = tiles[i].rect;
                let b = tiles[j].rect;
                let overlap_x = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
                let overlap_y = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
                assert!(
                    overlap_x <= eps || overlap_y <= eps,
                    "overlap between {a:?} and {b:?}"
                );
            }
        }
        let total: f64 = f64::from(area.w) * f64::from(area.h);
        let covered: f64 = tiles
            .iter()
            .map(|tile| f64::from(tile.rect.w) * f64::from(tile.rect.h))
            .sum();
        if total > 0.0 {
            assert!(
                (covered - total).abs() <= total * 1e-3,
                "covered area {covered} vs {total}"
            );
        }
    }

    fn assert_full_area_coverage(snapshot: &LayoutSnapshot, width: f32, height: f32) {
        let steps = 11;
        for iy in 0..steps {
            for ix in 0..steps {
                let x = (ix as f32 + 0.5) / steps as f32 * width;
                let y = (iy as f32 + 0.5) / steps as f32 * height;
                let hits: Vec<TileId> = snapshot
                    .tiles()
                    .iter()
                    .filter(|tile| tile.rect.contains(x, y))
                    .map(|tile| tile.id)
                    .collect();
                assert_eq!(hits.len(), 1, "point ({x}, {y}) hits {hits:?}");
                assert_eq!(snapshot.hit_test(x, y), Some(hits[0]));
            }
        }
    }

    fn two_item_fixture() -> Fixture {
        Fixture::new(&[("a", 50), ("b", 50)])
    }

    #[test]
    fn layout_is_deterministic_and_breaks_ties_consistently() {
        let raw = vec![
            (wide("Łódź"), 10),
            (wide("ą"), 10),
            (vec![0xD83D, 0xDE00, 0x0041], 10),
            (vec![0xD800, 0x0064], 10),
            (wide("z"), 30),
            (wide("zero"), 0),
            (wide("same"), 10),
            (wide("same"), 10),
        ];
        let fixture = Fixture::from_raw(&raw);
        let key = fixture.key(400.0, 300.0, 1.0);
        let inputs = fixture.inputs();
        let config = LayoutConfig { max_tiles: 4 };
        let expected = compute_layout(key, &inputs, config, None);

        for shift in 0..inputs.len() {
            let mut permuted: Vec<LayoutInput<'_>> = inputs.clone();
            permuted.rotate_left(shift);
            if shift % 2 == 1 {
                permuted.reverse();
            }
            let actual = compute_layout(key, &permuted, config, None);
            assert_eq!(actual.tiles(), expected.tiles());
            assert_eq!(actual.other(), expected.other());
            assert_eq!(actual, expected);
        }

        let mut reversed = inputs.clone();
        reversed.reverse();
        let actual = compute_layout(key, &reversed, config, None);
        assert_eq!(actual.tiles(), expected.tiles());
    }

    #[test]
    fn squarified_layout_satisfies_geometric_properties() {
        let mixed: Vec<(&str, u128)> = vec![
            ("max", u128::from(u64::MAX)),
            ("one", 1),
            ("huge", 500_000_000_000_000_000_000),
            ("mid", 4096),
            ("fifth", 4096),
        ];
        let forty: Vec<(String, u128)> = (0..40)
            .map(|index| {
                let weight = match index % 7 {
                    0 => u128::from(u64::MAX),
                    1 => 1,
                    2 => 1000,
                    3 => 1_000_000,
                    4 => 7,
                    5 => 0,
                    _ => (index as u128 + 1) * 13,
                };
                (format!("item-{index:02}"), weight)
            })
            .collect();

        struct Case {
            specs: Vec<(String, u128)>,
            width: f32,
            height: f32,
        }
        let cases = vec![
            Case {
                specs: vec![("max".into(), u128::from(u64::MAX))],
                width: 640.0,
                height: 360.0,
            },
            Case {
                specs: vec![("max".into(), u128::from(u64::MAX)), ("one".into(), 1)],
                width: 640.0,
                height: 360.0,
            },
            Case {
                specs: mixed
                    .iter()
                    .map(|(name, weight)| ((*name).to_string(), *weight))
                    .collect(),
                width: 800.0,
                height: 600.0,
            },
            Case {
                specs: forty,
                width: 1000.0,
                height: 700.0,
            },
            Case {
                specs: (0..5).map(|index| (format!("eq-{index}"), 25)).collect(),
                width: 500.0,
                height: 500.0,
            },
        ];

        for Case {
            specs,
            width,
            height,
        } in cases
        {
            let borrowed: Vec<(&str, u128)> = specs
                .iter()
                .map(|(name, weight)| (name.as_str(), *weight))
                .collect();
            let fixture = Fixture::new(&borrowed);
            let key = fixture.key(width, height, 1.0);
            let inputs = fixture.inputs();
            let snapshot = compute_layout(key, &inputs, LayoutConfig::default(), None);
            let positive = fixture.weights.iter().filter(|&&w| w > 0).count();
            assert_eq!(snapshot.tiles().len(), positive);
            let area = Rect {
                x: 0.0,
                y: 0.0,
                w: width,
                h: height,
            };
            assert_geometry(snapshot.tiles(), area);

            let total_weight: u128 = fixture.weights.iter().filter(|&&w| w > 0).copied().sum();
            let total_area = f64::from(width) * f64::from(height);
            for tile in snapshot.tiles() {
                let TileId::Node(id) = tile.id else {
                    panic!("unexpected Other tile");
                };
                let index = fixture.ids.iter().position(|&node| node == id).unwrap();
                let expected = total_area * (fixture.weights[index] as f64 / total_weight as f64);
                let actual = f64::from(tile.rect.w) * f64::from(tile.rect.h);
                let tolerance = expected * 0.02 + total_area * 1e-4 + 1e-3;
                assert!(
                    (actual - expected).abs() <= tolerance,
                    "tile area {actual} vs expected {expected} (tolerance {tolerance})"
                );
            }
            assert_full_area_coverage(&snapshot, width, height);
        }
    }

    #[test]
    fn edge_cases_are_empty_or_degenerate_without_panics() {
        let empty = Fixture::new(&[]);
        let key = empty.key(100.0, 100.0, 1.0);
        let inputs = empty.inputs();
        let snapshot = compute_layout(key, &inputs, LayoutConfig::default(), None);
        assert!(snapshot.tiles().is_empty());
        assert!(snapshot.other().is_none());

        let zeros = Fixture::new(&[("a", 0), ("b", 0)]);
        let key = zeros.key(100.0, 100.0, 1.0);
        let inputs = zeros.inputs();
        let snapshot = compute_layout(key, &inputs, LayoutConfig::default(), None);
        assert!(snapshot.tiles().is_empty());
        assert!(snapshot.other().is_none());

        for (width, height) in [
            (0.0, 100.0),
            (100.0, 0.0),
            (-1.0, 50.0),
            (50.0, -5.0),
            (f32::NAN, 50.0),
            (f32::INFINITY, 50.0),
        ] {
            let fixture = two_item_fixture();
            let key = fixture.key(width, height, 1.0);
            let inputs = fixture.inputs();
            let snapshot = compute_layout(key, &inputs, LayoutConfig::default(), None);
            assert!(snapshot.tiles().is_empty(), "viewport {width}x{height}");
        }

        let one = Fixture::new(&[("only", 5)]);
        let key = one.key(200.0, 100.0, 1.0);
        let inputs = one.inputs();
        let selected = one.ids[0];
        let snapshot = compute_layout(key, &inputs, LayoutConfig::default(), Some(selected));
        assert_eq!(snapshot.tiles().len(), 1);
        assert_eq!(snapshot.tiles()[0].id, TileId::Node(one.ids[0]));
        assert_eq!(snapshot.selected(), Some(selected));
        let rect = snapshot.tiles()[0].rect;
        assert!((rect.x).abs() <= 1e-3 && (rect.y).abs() <= 1e-3);
        assert!((rect.w - 200.0).abs() <= 1e-3 && (rect.h - 100.0).abs() <= 1e-3);

        let extreme = Fixture::new(&[
            ("max-a", u128::MAX),
            ("max-b", u128::MAX),
            ("u64", u128::from(u64::MAX)),
            ("one", 1),
            ("zero", 0),
        ]);
        let key = extreme.key(640.0, 480.0, 1.0);
        let inputs = extreme.inputs();
        let snapshot = compute_layout(key, &inputs, LayoutConfig::default(), None);
        assert_geometry(
            snapshot.tiles(),
            Rect {
                x: 0.0,
                y: 0.0,
                w: 640.0,
                h: 480.0,
            },
        );
        assert_eq!(snapshot.tiles().len(), 4);

        let config = LayoutConfig { max_tiles: 0 };
        let fixture = two_item_fixture();
        let key = fixture.key(200.0, 100.0, 1.0);
        let inputs = fixture.inputs();
        let snapshot = compute_layout(key, &inputs, config, None);
        assert_eq!(snapshot.tiles().len(), 1);
        assert_eq!(snapshot.tiles()[0].id, TileId::Other);
        let other = snapshot.other().expect("other group");
        assert_eq!(other.members, fixture.ids);
        assert_eq!(other.known_bytes, 100);

        let single = Fixture::new(&[("only", 5)]);
        let key = single.key(200.0, 100.0, 1.0);
        let inputs = single.inputs();
        let snapshot = compute_layout(key, &inputs, LayoutConfig { max_tiles: 0 }, None);
        assert_eq!(snapshot.tiles().len(), 1);
        assert_eq!(snapshot.tiles()[0].id, TileId::Node(single.ids[0]));
        assert!(snapshot.other().is_none());
    }

    #[test]
    fn other_tile_hides_members_and_expands_back() {
        let fixture = Fixture::new(&[
            ("f", 10),
            ("a", 60),
            ("e", 20),
            ("b", 50),
            ("d", 30),
            ("c", 40),
        ]);
        let key = fixture.key(300.0, 200.0, 1.0);
        let inputs = fixture.inputs();
        let config = LayoutConfig { max_tiles: 3 };
        let snapshot = compute_layout(key, &inputs, config, None);
        assert_eq!(snapshot.tiles().len(), 3);
        let node_tiles: Vec<Tile> = snapshot
            .tiles()
            .iter()
            .copied()
            .filter(|tile| matches!(tile.id, TileId::Node(_)))
            .collect();
        let other_tiles: Vec<Tile> = snapshot
            .tiles()
            .iter()
            .copied()
            .filter(|tile| tile.id == TileId::Other)
            .collect();
        assert_eq!(node_tiles.len(), 2);
        assert_eq!(other_tiles.len(), 1);
        let by_name = |name: &str| {
            let index = fixture
                .names
                .iter()
                .position(|units| units == &wide(name))
                .unwrap();
            fixture.ids[index]
        };
        assert_eq!(node_tiles[0].id, TileId::Node(by_name("a")));
        assert_eq!(node_tiles[1].id, TileId::Node(by_name("b")));

        let other = snapshot.other().expect("other group");
        assert_eq!(other.len(), 4);
        assert!(!other.is_empty());
        let expected_members = vec![by_name("c"), by_name("d"), by_name("e"), by_name("f")];
        assert_eq!(other.members, expected_members);
        assert_eq!(other.known_bytes, 40 + 30 + 20 + 10);

        let expanded = expand_other(&snapshot, &inputs);
        assert_eq!(expanded.len(), 4);
        let expanded_ids: Vec<NodeId> = expanded
            .iter()
            .map(|tile| match tile.id {
                TileId::Node(id) => id,
                TileId::Other => panic!("expanded tile must be a node"),
            })
            .collect();
        assert_eq!(expanded_ids, expected_members);
        let other_rect = other_tiles[0].rect;
        assert_geometry(&expanded, other_rect);

        let expand_total: u128 = 40 + 30 + 20 + 10;
        for tile in &expanded {
            let id = match tile.id {
                TileId::Node(id) => id,
                TileId::Other => unreachable!(),
            };
            let index = fixture.ids.iter().position(|&node| node == id).unwrap();
            let expected = f64::from(other_rect.w)
                * f64::from(other_rect.h)
                * (fixture.weights[index] as f64 / expand_total as f64);
            let actual = f64::from(tile.rect.w) * f64::from(tile.rect.h);
            assert!((actual - expected).abs() <= expected * 0.02 + 1e-2);
        }

        let config = LayoutConfig { max_tiles: 1 };
        let snapshot = compute_layout(key, &inputs, config, None);
        assert_eq!(snapshot.tiles().len(), 1);
        assert_eq!(snapshot.tiles()[0].id, TileId::Other);
        let other = snapshot.other().expect("other group");
        assert_eq!(other.len(), 6);
        assert_eq!(other.known_bytes, 210);
        let expanded = expand_other(&snapshot, &inputs);
        assert_eq!(expanded.len(), 6);
        assert_eq!(expanded.len(), other.members.len());
        for member in &other.members {
            let count = expanded
                .iter()
                .filter(|tile| tile.id == TileId::Node(*member))
                .count();
            assert_eq!(count, 1);
        }
        assert_geometry(&expanded, snapshot.tiles()[0].rect);

        let no_other = compute_layout(key, &inputs, LayoutConfig { max_tiles: 6 }, None);
        assert!(no_other.other().is_none());
        assert!(expand_other(&no_other, &inputs).is_empty());
    }

    #[test]
    fn shared_buffer_hit_test_and_target_constant() {
        assert_eq!(TILE_TARGET, 2000);
        assert_eq!(LayoutConfig::default().max_tiles, TILE_TARGET);
        assert_eq!(LayoutConfig::default().max_tiles, 2000);

        let fixture = two_item_fixture();
        let key = fixture.key(100.0, 100.0, 1.0);
        let inputs = fixture.inputs();
        let snapshot = compute_layout(key, &inputs, LayoutConfig::default(), None);
        assert_eq!(snapshot.tiles().len(), 2);
        for tile in snapshot.tiles() {
            let center_x = tile.rect.x + tile.rect.w / 2.0;
            let center_y = tile.rect.y + tile.rect.h / 2.0;
            assert_eq!(snapshot.hit_test(center_x, center_y), Some(tile.id));
        }
        // Every interior grid point, including the shared edge at x = 50, belongs
        // to exactly one tile of the single buffer.
        for iy in 0..10 {
            for ix in 0..10 {
                let x = ix as f32 * 10.0;
                let y = iy as f32 * 10.0;
                let hits = snapshot
                    .tiles()
                    .iter()
                    .filter(|tile| tile.rect.contains(x, y))
                    .count();
                assert_eq!(hits, 1, "point ({x}, {y})");
                assert!(snapshot.hit_test(x, y).is_some());
            }
        }
        assert_eq!(
            snapshot.hit_test(50.0, 50.0),
            Some(TileId::Node(fixture.ids[1]))
        );
        assert_eq!(snapshot.hit_test(-0.01, 50.0), None);
        assert_eq!(snapshot.hit_test(100.0, 50.0), None);
        assert_eq!(snapshot.hit_test(50.0, 100.0), None);

        let selected = snapshot.with_selected(Some(fixture.ids[0]));
        assert_eq!(selected.key(), snapshot.key());
        assert_eq!(selected.tiles(), snapshot.tiles());
        assert_eq!(selected.selected(), Some(fixture.ids[0]));
        assert_eq!(snapshot.selected(), None);

        let big: Vec<(String, u128)> = (0..2000)
            .map(|index| (format!("file-{index:04}"), (index as u128 + 1) * 3))
            .collect();
        let borrowed: Vec<(&str, u128)> = big
            .iter()
            .map(|(name, weight)| (name.as_str(), *weight))
            .collect();
        let fixture = Fixture::new(&borrowed);
        let key = fixture.key(1280.0, 720.0, 1.0);
        let inputs = fixture.inputs();
        let snapshot = compute_layout(key, &inputs, LayoutConfig::default(), None);
        assert_eq!(snapshot.tiles().len(), 2000);
        assert!(snapshot.other().is_none());
        assert_geometry(
            snapshot.tiles(),
            Rect {
                x: 0.0,
                y: 0.0,
                w: 1280.0,
                h: 720.0,
            },
        );

        let more: Vec<(String, u128)> = (0..2001)
            .map(|index| (format!("file-{index:04}"), (index as u128 % 17) + 1))
            .collect();
        let borrowed: Vec<(&str, u128)> = more
            .iter()
            .map(|(name, weight)| (name.as_str(), *weight))
            .collect();
        let fixture = Fixture::new(&borrowed);
        let key = fixture.key(1280.0, 720.0, 1.0);
        let inputs = fixture.inputs();
        let snapshot = compute_layout(key, &inputs, LayoutConfig::default(), None);
        assert_eq!(snapshot.tiles().len(), 2000);
        assert!(snapshot.other().is_some());
        assert_eq!(snapshot.other().unwrap().len(), 2);
    }

    #[test]
    fn truncated_layout_is_permutation_invariant_and_sorted() {
        let specs: Vec<(String, u128)> = (0..64u128)
            .map(|index| (format!("item-{index:02}"), (index % 5 + 1) * 10))
            .collect();
        let borrowed: Vec<(&str, u128)> = specs
            .iter()
            .map(|(name, weight)| (name.as_str(), *weight))
            .collect();
        let fixture = Fixture::new(&borrowed);
        let key = fixture.key(800.0, 500.0, 1.0);
        let inputs = fixture.inputs();

        let mut ordered: Vec<usize> = (0..specs.len()).collect();
        ordered.sort_by(|&a, &b| {
            specs[b]
                .1
                .cmp(&specs[a].1)
                .then_with(|| specs[a].0.cmp(&specs[b].0))
                .then_with(|| fixture.ids[a].cmp(&fixture.ids[b]))
        });

        for max_tiles in [1usize, 2, 7, 16, 64] {
            let config = LayoutConfig { max_tiles };
            let expected = compute_layout(key, &inputs, config, None);
            let visible = max_tiles - 1;
            assert_eq!(expected.tiles().len(), (visible + 1).min(specs.len()));
            if let Some(other) = expected.other() {
                assert_eq!(other.len(), specs.len() - visible);
                let member_indices: Vec<usize> = other
                    .members
                    .iter()
                    .map(|&id| fixture.ids.iter().position(|&node| node == id).unwrap())
                    .collect();
                assert_eq!(member_indices, ordered[visible..]);
                let hidden_bytes: u128 = member_indices
                    .iter()
                    .map(|&index| fixture.weights[index])
                    .sum();
                assert_eq!(other.known_bytes, hidden_bytes);
                let node_tiles: Vec<TileId> = expected
                    .tiles()
                    .iter()
                    .filter(|tile| matches!(tile.id, TileId::Node(_)))
                    .map(|tile| tile.id)
                    .collect();
                let expected_visible: Vec<TileId> = ordered[..visible]
                    .iter()
                    .map(|&index| TileId::Node(fixture.ids[index]))
                    .collect();
                assert_eq!(node_tiles, expected_visible);
            } else {
                assert_eq!(max_tiles, 64);
            }

            for shift in 1..inputs.len() {
                let mut permuted = inputs.clone();
                permuted.rotate_left(shift);
                if shift % 3 == 1 {
                    permuted.reverse();
                }
                let actual = compute_layout(key, &permuted, config, None);
                assert_eq!(actual, expected, "max_tiles {max_tiles} shift {shift}");
            }
        }
    }

    #[test]
    fn store_rejects_stale_layouts() {
        let mut fixture = two_item_fixture();
        let other_folder = fixture.tree.add_dir(fixture.root, &wide("other"));
        let generation = ScanId::next();
        let k1 = LayoutKey::new(generation, 3, fixture.root, 7, 200.0, 100.0, 1.0);
        assert_eq!(k1.width(), 200.0);
        assert_eq!(k1.height(), 100.0);
        assert_eq!(k1.scale(), 1.0);
        let inputs = fixture.inputs();
        let snapshot = compute_layout(k1, &inputs, LayoutConfig::default(), None);

        let mut store = LayoutStore::new();
        assert!(store.current().is_none());
        assert!(!store.is_current(&k1));
        assert!(store.tiles(&k1).is_none());
        assert!(store.hit_test(&k1, 1.0, 1.0).is_none());

        assert!(store.publish(&k1, snapshot.clone()));
        assert!(store.is_current(&k1));
        assert_eq!(store.current(), Some(&snapshot));
        assert_eq!(store.tiles(&k1), Some(snapshot.tiles()));
        assert!(store.hit_test(&k1, 1.0, 1.0).is_some());
        // Publishing the same key again is idempotent.
        assert!(store.publish(&k1, snapshot.clone()));
        assert_eq!(store.current(), Some(&snapshot));

        let variants = [
            LayoutKey::new(ScanId::next(), 3, fixture.root, 7, 200.0, 100.0, 1.0),
            LayoutKey::new(generation, 4, fixture.root, 7, 200.0, 100.0, 1.0),
            LayoutKey::new(generation, 3, other_folder, 7, 200.0, 100.0, 1.0),
            LayoutKey::new(generation, 3, fixture.root, 8, 200.0, 100.0, 1.0),
            LayoutKey::new(generation, 3, fixture.root, 7, 201.0, 100.0, 1.0),
            LayoutKey::new(generation, 3, fixture.root, 7, 200.0, 101.0, 1.0),
            LayoutKey::new(generation, 3, fixture.root, 7, 200.0, 100.0, 2.0),
        ];
        for new_key in variants {
            assert_ne!(new_key, k1);
            assert!(!store.is_current(&new_key));
            assert!(store.tiles(&new_key).is_none());
            assert!(store.hit_test(&new_key, 1.0, 1.0).is_none());
            assert!(!store.publish(&new_key, snapshot.clone()));
            assert_eq!(store.current(), Some(&snapshot));
            assert!(store.is_current(&k1));
        }

        // Background computation: snapshot was computed for k1 while the live
        // key is already a newer generation.
        let k2 = LayoutKey::new(ScanId::next(), 3, fixture.root, 7, 200.0, 100.0, 1.0);
        let snapshot_k2 = compute_layout(k2, &inputs, LayoutConfig::default(), None);
        assert!(!store.publish(&k2, snapshot.clone()));
        assert!(store.hit_test(&k2, 1.0, 1.0).is_none());
        assert_eq!(store.current(), Some(&snapshot));
        assert!(store.publish(&k2, snapshot_k2.clone()));
        assert!(store.is_current(&k2));
        assert_eq!(store.current(), Some(&snapshot_k2));
        assert!(store.hit_test(&k2, 1.0, 1.0).is_some());
        assert!(store.publish(&k2, snapshot_k2.clone()));

        let mut store_with_k2 = LayoutStore::new();
        let k3 = LayoutKey::new(ScanId::next(), 4, fixture.root, 7, 200.0, 100.0, 1.0);
        let snapshot_k3 = compute_layout(k3, &inputs, LayoutConfig::default(), None);
        assert!(store_with_k2.publish(&k3, snapshot_k3.clone()));
        assert!(!store_with_k2.publish(&k3, snapshot_k2.clone()));
        assert_eq!(store_with_k2.current(), Some(&snapshot_k3));

        // Selection updates require an exact key match.
        let mut store = LayoutStore::new();
        let _ = store.publish(&k1, snapshot.clone());
        assert!(!store.set_selected(&k2, Some(fixture.ids[0])));
        assert_eq!(store.current().unwrap().selected(), None);
        assert!(store.set_selected(&k1, Some(fixture.ids[0])));
        assert_eq!(store.current().unwrap().selected(), Some(fixture.ids[0]));
        assert_eq!(store.current().unwrap().tiles(), snapshot.tiles());
        assert_eq!(store.current().unwrap().key(), k1);
        assert!(store.set_selected(&k1, None));
        assert_eq!(store.current().unwrap().selected(), None);

        store.clear();
        assert!(store.current().is_none());
        assert!(!store.is_current(&k1));
        assert!(store.tiles(&k1).is_none());
        assert!(store.hit_test(&k1, 1.0, 1.0).is_none());
        assert!(!store.set_selected(&k1, Some(fixture.ids[0])));
    }

    use std::collections::HashSet;

    struct NestedSample {
        _tree: Tree,
        root: NodeId,
        a: NodeId,
        a1: NodeId,
        b: NodeId,
        b1: NodeId,
        c: NodeId,
        items: Vec<NestedItem>,
        children: HashMap<NodeId, Vec<NestedItem>>,
    }

    fn nested_sample() -> NestedSample {
        let mut tree = Tree::new();
        let root = tree.root();
        let a = tree.add_dir(root, &wide("A"));
        let a1 = tree.add_file(a, &wide("a1"), Some(300));
        let a2 = tree.add_file(a, &wide("a2"), Some(200));
        let b = tree.add_dir(a, &wide("B"));
        let b1 = tree.add_file(b, &wide("b1"), Some(100));
        let c = tree.add_file(root, &wide("C"), Some(400));
        let items = vec![
            NestedItem {
                id: a,
                bytes: 600,
                name: wide("A"),
                is_dir: true,
            },
            NestedItem {
                id: c,
                bytes: 400,
                name: wide("C"),
                is_dir: false,
            },
        ];
        let mut children = HashMap::new();
        children.insert(
            a,
            vec![
                NestedItem {
                    id: a1,
                    bytes: 300,
                    name: wide("a1"),
                    is_dir: false,
                },
                NestedItem {
                    id: a2,
                    bytes: 200,
                    name: wide("a2"),
                    is_dir: false,
                },
                NestedItem {
                    id: b,
                    bytes: 100,
                    name: wide("B"),
                    is_dir: true,
                },
            ],
        );
        children.insert(
            b,
            vec![NestedItem {
                id: b1,
                bytes: 100,
                name: wide("b1"),
                is_dir: false,
            }],
        );
        NestedSample {
            _tree: tree,
            root,
            a,
            a1,
            b,
            b1,
            c,
            items,
            children,
        }
    }

    fn nested_key(root: NodeId, width: f32, height: f32) -> LayoutKey {
        LayoutKey::new(ScanId::next(), 0, root, 0, width, height, 1.0)
    }

    /// Default nesting parameters; the sample's single-child directory `B` reaches
    /// depth 2 through `single_child_min_area`.
    fn nested_depth_config() -> NestedConfig {
        NestedConfig::default()
    }

    fn run_nested(
        key: LayoutKey,
        items: &[NestedItem],
        config: NestedConfig,
        selected: Option<NodeId>,
        children: &HashMap<NodeId, Vec<NestedItem>>,
        calls: &mut Vec<NodeId>,
    ) -> NestedSnapshot {
        let mut children_of = |id: NodeId| {
            calls.push(id);
            children.get(&id).cloned().unwrap_or_default()
        };
        compute_nested_layout(key, items, config, selected, &mut children_of)
    }

    fn nested_tile(snapshot: &NestedSnapshot, id: NodeId) -> NestedTile {
        snapshot
            .tiles()
            .iter()
            .copied()
            .find(|tile| tile.id == TileId::Node(id))
            .unwrap_or_else(|| panic!("missing tile for {id:?}"))
    }

    fn rect_center(rect: Rect) -> (f32, f32) {
        (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0)
    }

    fn assert_rect_inside(inner: Rect, outer: Rect) {
        let eps = area_eps(outer.w, outer.h);
        assert!(
            inner.x >= outer.x - eps && inner.y >= outer.y - eps,
            "rect {inner:?} outside origin of {outer:?}"
        );
        assert!(
            inner.x + inner.w <= outer.x + outer.w + eps
                && inner.y + inner.h <= outer.y + outer.h + eps,
            "rect {inner:?} outside bounds of {outer:?}"
        );
    }

    fn assert_tiles_disjoint(tiles: &[NestedTile]) {
        let eps = 1e-3;
        for i in 0..tiles.len() {
            for j in (i + 1)..tiles.len() {
                let a = tiles[i].rect;
                let b = tiles[j].rect;
                let overlap_x = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
                let overlap_y = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
                assert!(
                    overlap_x <= eps || overlap_y <= eps,
                    "overlap between {a:?} and {b:?}"
                );
            }
        }
    }

    #[test]
    fn nested_config_defaults_match_documented_values() {
        assert_eq!(NESTED_MAX_CHILDREN, 320);
        let config = NestedConfig::default();
        assert_eq!(config.max_tiles, TILE_TARGET);
        assert_eq!(config.max_depth, 3);
        assert_eq!(config.top_level_max, 600);
        assert_eq!(config.min_subdivide_width, 120.0);
        assert_eq!(config.min_subdivide_height, 84.0);
        assert_eq!(config.child_padding, 3.0);
        assert_eq!(config.header_height, 14.0);
        assert_eq!(config.max_child_padding, 8.0);
        assert_eq!(config.max_header_height, 34.0);
        assert_eq!(config.min_children, 2);
        assert_eq!(config.single_child_min_area, 12000.0);
    }

    #[test]
    fn nested_layout_subdivides_directories_up_to_max_depth() {
        let sample = nested_sample();
        let key = nested_key(sample.root, 1600.0, 1200.0);

        let mut calls = Vec::new();
        let snapshot = run_nested(
            key,
            &sample.items,
            nested_depth_config(),
            None,
            &sample.children,
            &mut calls,
        );

        assert_eq!(snapshot.top_level().len(), 2);
        assert_eq!(snapshot.top_level()[0].id, TileId::Node(sample.a));
        assert_eq!(snapshot.top_level()[1].id, TileId::Node(sample.c));
        assert!(snapshot.top_level().iter().all(|tile| tile.depth == 0));
        assert_eq!(
            snapshot.tiles().iter().map(|tile| tile.depth).max(),
            Some(2)
        );

        let a_tile = nested_tile(&snapshot, sample.a);
        let b_tile = nested_tile(&snapshot, sample.b);
        let b1_tile = nested_tile(&snapshot, sample.b1);
        assert_eq!(a_tile.depth, 0);
        assert_eq!(b_tile.depth, 1);
        assert_eq!(b1_tile.depth, 2);
        assert_eq!(snapshot.tiles().iter().filter(|t| t.depth == 2).count(), 1);

        let depth1: Vec<NestedTile> = snapshot
            .tiles()
            .iter()
            .copied()
            .filter(|tile| tile.depth == 1)
            .collect();
        assert_eq!(depth1.len(), 3);
        let depth1_ids: Vec<TileId> = depth1.iter().map(|tile| tile.id).collect();
        assert!(depth1_ids.contains(&TileId::Node(sample.a1)));
        assert!(depth1_ids.contains(&TileId::Node(sample.b)));
        for tile in &depth1 {
            assert_rect_inside(tile.rect, a_tile.rect);
        }
        assert_tiles_disjoint(&depth1);
        assert_rect_inside(b1_tile.rect, b_tile.rect);

        let (pad, header) = chrome_for(a_tile.rect, &nested_depth_config());
        let inner_a = Rect {
            x: a_tile.rect.x + pad,
            y: a_tile.rect.y + pad + header,
            w: a_tile.rect.w - 2.0 * pad,
            h: a_tile.rect.h - 2.0 * pad - header,
        };
        for tile in &depth1 {
            assert_rect_inside(tile.rect, inner_a);
        }

        assert!(snapshot.tiles().iter().all(|tile| tile.depth <= 2));
        assert_eq!(calls, vec![sample.a, sample.b]);

        let position = |id: NodeId| {
            snapshot
                .tiles()
                .iter()
                .position(|tile| tile.id == TileId::Node(id))
                .unwrap()
        };
        assert!(position(sample.a) < position(sample.a1));
        assert!(position(sample.a) < position(sample.b));
        assert!(position(sample.b) < position(sample.b1));

        let mut calls = Vec::new();
        let shallow = run_nested(
            key,
            &sample.items,
            NestedConfig {
                max_depth: 0,
                ..nested_depth_config()
            },
            None,
            &sample.children,
            &mut calls,
        );
        assert_eq!(shallow.tiles().len(), 2);
        assert!(shallow.tiles().iter().all(|tile| tile.depth == 0));
        assert!(calls.is_empty());

        let mut calls = Vec::new();
        let one_level = run_nested(
            key,
            &sample.items,
            NestedConfig {
                max_depth: 1,
                ..nested_depth_config()
            },
            None,
            &sample.children,
            &mut calls,
        );
        assert_eq!(one_level.tiles().len(), 5);
        assert!(one_level.tiles().iter().all(|tile| tile.depth <= 1));
        assert!(
            !one_level
                .tiles()
                .iter()
                .any(|tile| tile.id == TileId::Node(sample.b1))
        );
        assert_eq!(calls, vec![sample.a]);
    }

    #[test]
    fn nested_hit_test_prefers_deepest_tile() {
        let sample = nested_sample();
        let key = nested_key(sample.root, 1600.0, 1200.0);
        let mut calls = Vec::new();
        let snapshot = run_nested(
            key,
            &sample.items,
            nested_depth_config(),
            Some(sample.a),
            &sample.children,
            &mut calls,
        );
        assert_eq!(snapshot.selected(), Some(sample.a));

        let a_tile = nested_tile(&snapshot, sample.a);
        let b_tile = nested_tile(&snapshot, sample.b);
        let a1_tile = nested_tile(&snapshot, sample.a1);
        let b1_tile = nested_tile(&snapshot, sample.b1);

        let (x, y) = rect_center(a1_tile.rect);
        assert_eq!(snapshot.hit_test(x, y), Some(TileId::Node(sample.a1)));

        let (x, y) = rect_center(b1_tile.rect);
        assert_eq!(snapshot.hit_test(x, y), Some(TileId::Node(sample.b1)));

        assert_eq!(
            snapshot.hit_test(a_tile.rect.x + 1.0, a_tile.rect.y + 1.0),
            Some(TileId::Node(sample.a))
        );
        assert_eq!(
            snapshot.hit_test(b_tile.rect.x + 1.0, b_tile.rect.y + 1.0),
            Some(TileId::Node(sample.b))
        );
        assert_eq!(snapshot.hit_test(-1.0, 10.0), None);
        assert_eq!(snapshot.hit_test(1600.0, 10.0), None);
        assert_eq!(snapshot.hit_test(10.0, 1200.0), None);
        assert_eq!(snapshot.hit_test(f32::NAN, 10.0), None);
    }

    #[test]
    fn nested_layout_respects_tile_budget() {
        let sample = nested_sample();
        let key = nested_key(sample.root, 1600.0, 1200.0);

        let mut calls = Vec::new();
        let snapshot = run_nested(
            key,
            &sample.items,
            NestedConfig {
                max_tiles: 4,
                ..NestedConfig::default()
            },
            None,
            &sample.children,
            &mut calls,
        );
        assert!(snapshot.tiles().len() <= 4);
        assert_eq!(snapshot.tiles().len(), 2);
        assert!(snapshot.tiles().iter().all(|tile| tile.depth == 0));

        let mut calls = Vec::new();
        let snapshot = run_nested(
            key,
            &sample.items,
            NestedConfig {
                max_tiles: 5,
                ..NestedConfig::default()
            },
            None,
            &sample.children,
            &mut calls,
        );
        assert!(snapshot.tiles().len() <= 5);
        assert_eq!(snapshot.tiles().len(), 5);
        assert_eq!(snapshot.tiles().iter().filter(|t| t.depth == 1).count(), 3);
        assert!(snapshot.tiles().iter().all(|tile| tile.depth <= 1));
        assert_eq!(calls, vec![sample.a]);
    }

    #[test]
    fn nested_layout_is_deterministic_for_any_input_order() {
        let sample = nested_sample();
        let key = nested_key(sample.root, 1600.0, 1200.0);
        let mut calls = Vec::new();
        let baseline = run_nested(
            key,
            &sample.items,
            nested_depth_config(),
            None,
            &sample.children,
            &mut calls,
        );

        let mut reversed_items = sample.items.clone();
        reversed_items.reverse();
        let mut reversed_children = sample.children.clone();
        for list in reversed_children.values_mut() {
            list.reverse();
        }
        let mut calls = Vec::new();
        let shuffled = run_nested(
            key,
            &reversed_items,
            nested_depth_config(),
            None,
            &reversed_children,
            &mut calls,
        );
        assert_eq!(shuffled.tiles(), baseline.tiles());
        assert_eq!(shuffled.top_level(), baseline.top_level());
        assert_eq!(shuffled.other(), baseline.other());

        let mut rotated_items = sample.items.clone();
        rotated_items.rotate_left(1);
        let mut rotated_children = sample.children.clone();
        for list in rotated_children.values_mut() {
            if !list.is_empty() {
                list.rotate_left(1);
            }
        }
        let mut calls = Vec::new();
        let rotated = run_nested(
            key,
            &rotated_items,
            nested_depth_config(),
            None,
            &rotated_children,
            &mut calls,
        );
        assert_eq!(rotated.tiles(), baseline.tiles());

        let mut calls = Vec::new();
        let repeated = run_nested(
            key,
            &sample.items,
            nested_depth_config(),
            None,
            &sample.children,
            &mut calls,
        );
        assert_eq!(repeated, baseline);
        assert_eq!(repeated.tiles(), baseline.tiles());
    }

    #[test]
    fn nested_truncated_top_level_is_permutation_invariant() {
        let mut tree = Tree::new();
        let root = tree.root();
        let mut items = Vec::new();
        let mut children = HashMap::new();
        for index in 0..30u128 {
            let name = format!("d{index:02}");
            let bytes = 1000 - index;
            let is_dir = index % 2 == 0;
            let id = if is_dir {
                tree.add_dir(root, &wide(&name))
            } else {
                tree.add_file(root, &wide(&name), Some(bytes as u64))
            };
            if is_dir {
                let c1 = tree.add_file(id, &wide("x"), Some(60));
                let c2 = tree.add_file(id, &wide("y"), Some(40));
                children.insert(
                    id,
                    vec![
                        NestedItem {
                            id: c1,
                            bytes: 60,
                            name: wide("x"),
                            is_dir: false,
                        },
                        NestedItem {
                            id: c2,
                            bytes: 40,
                            name: wide("y"),
                            is_dir: false,
                        },
                    ],
                );
            }
            items.push(NestedItem {
                id,
                bytes,
                name: wide(&name),
                is_dir,
            });
        }
        let key = nested_key(root, 1600.0, 1200.0);
        let config = NestedConfig {
            max_tiles: 80,
            top_level_max: 12,
            ..NestedConfig::default()
        };
        let mut calls = Vec::new();
        let baseline = run_nested(key, &items, config, None, &children, &mut calls);
        assert_eq!(baseline.top_level().len(), 12);
        let other = baseline.other().expect("other group");
        assert_eq!(other.len(), 30 - 11);
        assert!(baseline.tiles().iter().any(|tile| tile.depth == 1));

        for shift in 1..items.len() {
            let mut permuted = items.clone();
            permuted.rotate_left(shift);
            if shift % 2 == 1 {
                permuted.reverse();
            }
            let mut calls = Vec::new();
            let actual = run_nested(key, &permuted, config, None, &children, &mut calls);
            assert_eq!(actual.tiles(), baseline.tiles(), "shift {shift}");
            assert_eq!(actual.other(), baseline.other(), "shift {shift}");
        }
    }

    #[test]
    fn nested_layout_limits_and_edge_cases() {
        // Only the largest children fit in the per-folder budget.
        let mut tree = Tree::new();
        let root = tree.root();
        let parent = tree.add_dir(root, &wide("P"));
        let mut child_items = Vec::new();
        let mut expected = HashSet::new();
        for index in 0..400u128 {
            let weight = index + 1;
            let name = format!("c{index:03}");
            let id = tree.add_file(parent, &wide(&name), Some(weight as u64));
            if weight > 400 - NESTED_MAX_CHILDREN as u128 {
                expected.insert(id);
            }
            child_items.push(NestedItem {
                id,
                bytes: weight,
                name: wide(&name),
                is_dir: false,
            });
        }
        assert_eq!(expected.len(), NESTED_MAX_CHILDREN);
        let parent_bytes: u128 = child_items.iter().map(|child| child.bytes).sum();
        let items = vec![NestedItem {
            id: parent,
            bytes: parent_bytes,
            name: wide("P"),
            is_dir: true,
        }];
        let mut children = HashMap::new();
        children.insert(parent, child_items);
        let key = nested_key(root, 1600.0, 1200.0);
        let mut calls = Vec::new();
        let snapshot = run_nested(
            key,
            &items,
            NestedConfig::default(),
            None,
            &children,
            &mut calls,
        );
        assert_eq!(calls, vec![parent]);
        let depth1: Vec<NestedTile> = snapshot
            .tiles()
            .iter()
            .copied()
            .filter(|tile| tile.depth == 1)
            .collect();
        assert_eq!(depth1.len(), NESTED_MAX_CHILDREN);
        let actual: HashSet<NodeId> = depth1
            .iter()
            .filter_map(|tile| match tile.id {
                TileId::Node(id) => Some(id),
                TileId::Other => None,
            })
            .collect();
        assert_eq!(actual, expected);

        // A directory with fewer children than min_children is not subdivided.
        let mut tree = Tree::new();
        let root = tree.root();
        let parent = tree.add_dir(root, &wide("P"));
        let only_child = tree.add_file(parent, &wide("only"), Some(100));
        let items = vec![NestedItem {
            id: parent,
            bytes: 100,
            name: wide("P"),
            is_dir: true,
        }];
        let mut children = HashMap::new();
        children.insert(
            parent,
            vec![NestedItem {
                id: only_child,
                bytes: 100,
                name: wide("only"),
                is_dir: false,
            }],
        );
        let key = nested_key(root, 800.0, 600.0);
        let mut calls = Vec::new();
        let snapshot = run_nested(
            key,
            &items,
            NestedConfig {
                single_child_min_area: 1_000_000.0,
                ..NestedConfig::default()
            },
            None,
            &children,
            &mut calls,
        );
        assert_eq!(snapshot.tiles().len(), 1);
        assert_eq!(snapshot.tiles()[0].id, TileId::Node(parent));
        assert_eq!(calls, vec![parent]);

        // Tiles smaller than the subdivision thresholds never invoke the callback.
        let sample = nested_sample();
        for (width, height) in [(100.0, 80.0), (300.0, 80.0), (100.0, 300.0)] {
            let key = nested_key(sample.root, width, height);
            let mut calls = Vec::new();
            let snapshot = run_nested(
                key,
                &sample.items,
                NestedConfig::default(),
                None,
                &sample.children,
                &mut calls,
            );
            assert!(calls.is_empty(), "callback called at {width}x{height}");
            assert!(snapshot.tiles().iter().all(|tile| tile.depth == 0));
        }
        // Even with zero thresholds a non-positive inner rectangle is not subdivided.
        let key = nested_key(sample.root, 50.0, 10.0);
        let mut calls = Vec::new();
        let snapshot = run_nested(
            key,
            &sample.items,
            NestedConfig {
                min_subdivide_width: 0.0,
                min_subdivide_height: 0.0,
                ..NestedConfig::default()
            },
            None,
            &sample.children,
            &mut calls,
        );
        assert!(calls.is_empty());
        assert!(snapshot.tiles().iter().all(|tile| tile.depth == 0));

        // Empty input, all-zero weights and invalid viewports yield an empty layout.
        let no_children = HashMap::new();
        let key = nested_key(sample.root, 400.0, 300.0);
        let mut calls = Vec::new();
        let empty = run_nested(
            key,
            &[],
            NestedConfig::default(),
            None,
            &no_children,
            &mut calls,
        );
        assert!(empty.tiles().is_empty());
        assert!(empty.other().is_none());
        assert!(empty.top_level().is_empty());
        assert!(calls.is_empty());

        let zeros = vec![
            NestedItem {
                id: sample.a,
                bytes: 0,
                name: wide("A"),
                is_dir: true,
            },
            NestedItem {
                id: sample.c,
                bytes: 0,
                name: wide("C"),
                is_dir: false,
            },
        ];
        let mut calls = Vec::new();
        let zero_snapshot = run_nested(
            key,
            &zeros,
            NestedConfig::default(),
            None,
            &sample.children,
            &mut calls,
        );
        assert!(zero_snapshot.tiles().is_empty());
        assert!(zero_snapshot.other().is_none());
        assert!(calls.is_empty());

        let three = vec![
            NestedItem {
                id: sample.a,
                bytes: 100,
                name: wide("A"),
                is_dir: true,
            },
            NestedItem {
                id: sample.c,
                bytes: 100,
                name: wide("C"),
                is_dir: false,
            },
            NestedItem {
                id: sample.b,
                bytes: 100,
                name: wide("B"),
                is_dir: true,
            },
        ];
        let config = NestedConfig {
            max_tiles: 2,
            ..NestedConfig::default()
        };
        for (width, height) in [
            (0.0, 300.0),
            (-1.0, 300.0),
            (300.0, 0.0),
            (300.0, -5.0),
            (f32::NAN, 300.0),
            (f32::INFINITY, 300.0),
        ] {
            let key = nested_key(sample.root, width, height);
            let mut calls = Vec::new();
            let snapshot = run_nested(key, &three, config, None, &sample.children, &mut calls);
            assert!(
                snapshot.tiles().is_empty(),
                "viewport {width}x{height} should be empty"
            );
            assert!(snapshot.other().is_none());
            assert!(calls.is_empty());
        }

        // An Other group consumes the whole budget; no callback at all.
        let four = vec![
            NestedItem {
                id: sample.a,
                bytes: 100,
                name: wide("A"),
                is_dir: true,
            },
            NestedItem {
                id: sample.c,
                bytes: 90,
                name: wide("C"),
                is_dir: false,
            },
            NestedItem {
                id: sample.b,
                bytes: 80,
                name: wide("B"),
                is_dir: true,
            },
            NestedItem {
                id: sample.b1,
                bytes: 70,
                name: wide("b1"),
                is_dir: false,
            },
        ];
        let key = nested_key(sample.root, 800.0, 600.0);
        let mut calls = Vec::new();
        let snapshot = run_nested(key, &four, config, None, &sample.children, &mut calls);
        assert!(snapshot.other().is_some());
        assert_eq!(snapshot.tiles().len(), 2);
        assert!(snapshot.tiles().iter().any(|tile| tile.id == TileId::Other));
        assert!(snapshot.tiles().iter().all(|tile| tile.depth == 0));
        assert!(calls.is_empty());

        // Files and childless directories are never subdivided; files never call back.
        let top_items = vec![
            NestedItem {
                id: sample.a,
                bytes: 100,
                name: wide("A"),
                is_dir: true,
            },
            NestedItem {
                id: sample.c,
                bytes: 100,
                name: wide("C"),
                is_dir: false,
            },
            NestedItem {
                id: sample.b1,
                bytes: 100,
                name: wide("b1"),
                is_dir: false,
            },
        ];
        let mut children = HashMap::new();
        children.insert(
            sample.a,
            vec![
                NestedItem {
                    id: sample.a1,
                    bytes: 60,
                    name: wide("a1"),
                    is_dir: false,
                },
                NestedItem {
                    id: sample.b,
                    bytes: 40,
                    name: wide("B"),
                    is_dir: true,
                },
            ],
        );
        let key = nested_key(sample.root, 800.0, 600.0);
        let mut calls = Vec::new();
        let snapshot = run_nested(
            key,
            &top_items,
            NestedConfig::default(),
            None,
            &children,
            &mut calls,
        );
        assert_eq!(calls, vec![sample.a, sample.b]);
        assert!(!calls.contains(&sample.c));
        assert!(!calls.contains(&sample.b1));
        assert!(snapshot.tiles().iter().all(|tile| tile.depth <= 1));
        assert_eq!(nested_tile(&snapshot, sample.b).depth, 1);
    }

    #[test]
    fn nested_store_rejects_stale_layouts() {
        let sample = nested_sample();
        let generation = ScanId::next();
        let k1 = LayoutKey::new(generation, 3, sample.root, 7, 1600.0, 1200.0, 1.0);
        let mut calls = Vec::new();
        let snapshot = run_nested(
            k1,
            &sample.items,
            nested_depth_config(),
            None,
            &sample.children,
            &mut calls,
        );

        let mut store = NestedLayoutStore::new();
        assert!(store.current().is_none());
        assert!(!store.is_current(&k1));
        assert!(store.tiles(&k1).is_none());
        assert!(store.hit_test(&k1, 1.0, 1.0).is_none());

        assert!(store.publish(&k1, snapshot.clone()));
        assert!(store.is_current(&k1));
        assert_eq!(store.current(), Some(&snapshot));
        assert_eq!(store.tiles(&k1), Some(snapshot.tiles()));
        let (hx, hy) = rect_center(snapshot.tiles()[0].rect);
        assert_eq!(store.hit_test(&k1, hx, hy), snapshot.hit_test(hx, hy));
        assert!(store.hit_test(&k1, hx, hy).is_some());
        assert!(store.publish(&k1, snapshot.clone()));
        assert_eq!(store.current(), Some(&snapshot));

        let variants = [
            LayoutKey::new(ScanId::next(), 3, sample.root, 7, 1600.0, 1200.0, 1.0),
            LayoutKey::new(generation, 4, sample.root, 7, 1600.0, 1200.0, 1.0),
            LayoutKey::new(generation, 3, sample.a, 7, 1600.0, 1200.0, 1.0),
            LayoutKey::new(generation, 3, sample.root, 8, 1600.0, 1200.0, 1.0),
            LayoutKey::new(generation, 3, sample.root, 7, 1601.0, 1200.0, 1.0),
            LayoutKey::new(generation, 3, sample.root, 7, 1600.0, 1201.0, 1.0),
            LayoutKey::new(generation, 3, sample.root, 7, 1600.0, 1200.0, 2.0),
        ];
        for new_key in variants {
            assert_ne!(new_key, k1);
            assert!(!store.is_current(&new_key));
            assert!(store.tiles(&new_key).is_none());
            assert!(store.hit_test(&new_key, hx, hy).is_none());
            assert!(!store.publish(&new_key, snapshot.clone()));
            assert_eq!(store.current(), Some(&snapshot));
            assert!(store.is_current(&k1));
        }

        let k2 = LayoutKey::new(ScanId::next(), 3, sample.root, 7, 1600.0, 1200.0, 1.0);
        let mut calls = Vec::new();
        let snapshot_k2 = run_nested(
            k2,
            &sample.items,
            nested_depth_config(),
            None,
            &sample.children,
            &mut calls,
        );
        assert!(!store.publish(&k2, snapshot.clone()));
        assert!(store.hit_test(&k2, hx, hy).is_none());
        assert_eq!(store.current(), Some(&snapshot));
        assert!(store.publish(&k2, snapshot_k2.clone()));
        assert!(store.is_current(&k2));
        assert_eq!(store.current(), Some(&snapshot_k2));
        assert!(store.hit_test(&k2, hx, hy).is_some());

        // Selection updates require an exact key match and keep geometry.
        let mut store = NestedLayoutStore::new();
        let _ = store.publish(&k1, snapshot.clone());
        assert!(!store.set_selected(&k2, Some(sample.a)));
        assert_eq!(store.current().unwrap().selected(), None);
        assert!(store.set_selected(&k1, Some(sample.a)));
        assert_eq!(store.current().unwrap().selected(), Some(sample.a));
        assert_eq!(store.current().unwrap().tiles(), snapshot.tiles());
        assert_eq!(store.current().unwrap().key(), k1);
        assert!(store.set_selected(&k1, None));
        assert_eq!(store.current().unwrap().selected(), None);

        store.clear();
        assert!(store.current().is_none());
        assert!(!store.is_current(&k1));
        assert!(store.tiles(&k1).is_none());
        assert!(store.hit_test(&k1, hx, hy).is_none());
        assert!(!store.set_selected(&k1, Some(sample.a)));
    }

    #[test]
    fn expand_other_uses_first_occurrence_for_duplicate_ids() {
        let fixture = Fixture::new(&[("a", 10), ("b", 20), ("c", 30), ("d", 40)]);
        let key = fixture.key(300.0, 200.0, 1.0);
        let inputs = fixture.inputs();
        let snapshot = compute_layout(key, &inputs, LayoutConfig { max_tiles: 3 }, None);
        assert!(snapshot.other().is_some());
        let clean = expand_other(&snapshot, &inputs);
        assert_eq!(clean.len(), 2);

        let mut with_duplicate = inputs.clone();
        with_duplicate.push(LayoutInput {
            id: fixture.ids[0],
            bytes: 999,
            name: &fixture.names[0],
        });
        assert_eq!(expand_other(&snapshot, &with_duplicate), clean);
    }

    #[test]
    fn nested_chrome_scales_with_tile_size() {
        let sample = nested_sample();
        let key = nested_key(sample.root, 1600.0, 1200.0);
        let mut calls = Vec::new();
        let snapshot = run_nested(
            key,
            &sample.items,
            NestedConfig::default(),
            None,
            &sample.children,
            &mut calls,
        );
        let a_tile = nested_tile(&snapshot, sample.a);
        assert!(a_tile.rect.w.min(a_tile.rect.h) >= 360.0);
        let child = nested_tile(&snapshot, sample.a1);
        assert_eq!(child.depth, 1);
        assert!(
            child.rect.y > a_tile.rect.y + 14.0 + 3.0 + 1.0,
            "large tile child starts at {} inside parent {}",
            child.rect.y,
            a_tile.rect.y
        );
        let (pad, header) = chrome_for(a_tile.rect, &NestedConfig::default());
        assert!(pad > 3.0 && header > 14.0);
        assert!((child.rect.y - (a_tile.rect.y + pad + header)).abs() <= 0.01);

        // A tile whose smaller side is at most 120 px uses the base chrome.
        let mut tree = Tree::new();
        let root = tree.root();
        let parent = tree.add_dir(root, &wide("P"));
        let c1 = tree.add_file(parent, &wide("c1"), Some(60));
        let c2 = tree.add_file(parent, &wide("c2"), Some(40));
        let items = vec![NestedItem {
            id: parent,
            bytes: 100,
            name: wide("P"),
            is_dir: true,
        }];
        let mut children = HashMap::new();
        children.insert(
            parent,
            vec![
                NestedItem {
                    id: c1,
                    bytes: 60,
                    name: wide("c1"),
                    is_dir: false,
                },
                NestedItem {
                    id: c2,
                    bytes: 40,
                    name: wide("c2"),
                    is_dir: false,
                },
            ],
        );
        let key = nested_key(root, 120.0, 100.0);
        let mut calls = Vec::new();
        let small_snapshot = run_nested(
            key,
            &items,
            NestedConfig::default(),
            None,
            &children,
            &mut calls,
        );
        let parent_tile = nested_tile(&small_snapshot, parent);
        assert_eq!(
            chrome_for(parent_tile.rect, &NestedConfig::default()),
            (3.0, 14.0)
        );
        let small_child = nested_tile(&small_snapshot, c1);
        assert_eq!(small_child.depth, 1);
        assert!((small_child.rect.y - (parent_tile.rect.y + 14.0 + 3.0)).abs() <= 0.01);
    }

    #[test]
    fn nested_depth_three_subdivides_with_smaller_thresholds() {
        let mut tree = Tree::new();
        let root = tree.root();
        let a = tree.add_dir(root, &wide("A"));
        let b = tree.add_dir(a, &wide("B"));
        let c = tree.add_dir(b, &wide("C"));
        let e = tree.add_file(c, &wide("E"), Some(100));
        let d = tree.add_dir(c, &wide("D"));
        let f = tree.add_file(d, &wide("F"), Some(10));
        let items = vec![NestedItem {
            id: a,
            bytes: 110,
            name: wide("A"),
            is_dir: true,
        }];
        let mut children = HashMap::new();
        children.insert(
            a,
            vec![NestedItem {
                id: b,
                bytes: 110,
                name: wide("B"),
                is_dir: true,
            }],
        );
        children.insert(
            b,
            vec![NestedItem {
                id: c,
                bytes: 110,
                name: wide("C"),
                is_dir: true,
            }],
        );
        children.insert(
            c,
            vec![
                NestedItem {
                    id: e,
                    bytes: 100,
                    name: wide("E"),
                    is_dir: false,
                },
                NestedItem {
                    id: d,
                    bytes: 10,
                    name: wide("D"),
                    is_dir: true,
                },
            ],
        );
        children.insert(
            d,
            vec![NestedItem {
                id: f,
                bytes: 10,
                name: wide("F"),
                is_dir: false,
            }],
        );
        let key = nested_key(root, 2000.0, 1400.0);
        let mut calls = Vec::new();
        let snapshot = run_nested(
            key,
            &items,
            NestedConfig::default(),
            None,
            &children,
            &mut calls,
        );
        assert_eq!(
            snapshot.tiles().iter().map(|tile| tile.depth).max(),
            Some(3)
        );
        assert!(snapshot.tiles().iter().all(|tile| tile.depth <= 3));
        assert_eq!(nested_tile(&snapshot, e).depth, 3);
        assert_eq!(nested_tile(&snapshot, d).depth, 3);
        assert!(
            snapshot
                .tiles()
                .iter()
                .all(|tile| tile.id != TileId::Node(f))
        );
        assert_eq!(calls, vec![a, b, c]);

        // A depth-2 tile narrower than the 66 px width threshold is not divided.
        let mut tree = Tree::new();
        let root = tree.root();
        let top = tree.add_dir(root, &wide("T"));
        let mut children = HashMap::new();
        let mut top_children = Vec::new();
        let mut all_call_dirs = vec![top];
        for index in 0..2u128 {
            let b_name = format!("B{index}");
            let b_dir = tree.add_dir(top, &wide(&b_name));
            top_children.push(NestedItem {
                id: b_dir,
                bytes: 50,
                name: wide(&b_name),
                is_dir: true,
            });
            all_call_dirs.push(b_dir);
            let mut b_children = Vec::new();
            for j in 0..2u128 {
                let c_name = format!("C{index}{j}");
                let c_dir = tree.add_dir(b_dir, &wide(&c_name));
                let leaf = tree.add_file(c_dir, &wide("leaf"), Some(1));
                b_children.push(NestedItem {
                    id: c_dir,
                    bytes: 50,
                    name: wide(&c_name),
                    is_dir: true,
                });
                children.insert(
                    c_dir,
                    vec![NestedItem {
                        id: leaf,
                        bytes: 1,
                        name: wide("leaf"),
                        is_dir: false,
                    }],
                );
            }
            children.insert(b_dir, b_children);
        }
        children.insert(top, top_children);
        let items = vec![NestedItem {
            id: top,
            bytes: 100,
            name: wide("T"),
            is_dir: true,
        }];
        let key = nested_key(root, 200.0, 100.0);
        let mut calls = Vec::new();
        let snapshot = run_nested(
            key,
            &items,
            NestedConfig::default(),
            None,
            &children,
            &mut calls,
        );
        assert_eq!(
            snapshot.tiles().iter().map(|tile| tile.depth).max(),
            Some(2)
        );
        assert_eq!(calls, all_call_dirs);
        let depth2: Vec<NestedTile> = snapshot
            .tiles()
            .iter()
            .copied()
            .filter(|tile| tile.depth == 2)
            .collect();
        assert_eq!(depth2.len(), 4);
        assert!(depth2.iter().all(|tile| tile.rect.w < 66.0));
    }

    #[test]
    fn nested_single_dominant_child_in_large_tile() {
        let mut tree = Tree::new();
        let root = tree.root();
        let parent = tree.add_dir(root, &wide("P"));
        let only = tree.add_file(parent, &wide("only"), Some(100));
        let items = vec![NestedItem {
            id: parent,
            bytes: 100,
            name: wide("P"),
            is_dir: true,
        }];
        let mut children = HashMap::new();
        children.insert(
            parent,
            vec![NestedItem {
                id: only,
                bytes: 100,
                name: wide("only"),
                is_dir: false,
            }],
        );

        let key = nested_key(root, 400.0, 300.0);
        let mut calls = Vec::new();
        let large = run_nested(
            key,
            &items,
            NestedConfig::default(),
            None,
            &children,
            &mut calls,
        );
        assert_eq!(nested_tile(&large, only).depth, 1);
        assert_eq!(calls, vec![parent]);

        let key = nested_key(root, 120.0, 84.0);
        let mut calls = Vec::new();
        let small = run_nested(
            key,
            &items,
            NestedConfig::default(),
            None,
            &children,
            &mut calls,
        );
        assert_eq!(small.tiles().len(), 1);
        assert_eq!(small.tiles()[0].id, TileId::Node(parent));
        assert!(small.tiles().iter().all(|tile| tile.depth == 0));
        assert_eq!(calls, vec![parent]);
    }

    #[test]
    fn nested_top_level_max_leaves_budget_for_children() {
        let mut tree = Tree::new();
        let root = tree.root();
        let mut items = Vec::with_capacity(40);
        let mut children = HashMap::new();
        for index in 0..40u128 {
            let name = format!("d{index:02}");
            let bytes = 1000 - index;
            let is_dir = index < 10;
            let id = if is_dir {
                tree.add_dir(root, &wide(&name))
            } else {
                tree.add_file(root, &wide(&name), Some(bytes as u64))
            };
            if is_dir {
                let c1 = tree.add_file(id, &wide("x"), Some(50));
                let c2 = tree.add_file(id, &wide("y"), Some(30));
                children.insert(
                    id,
                    vec![
                        NestedItem {
                            id: c1,
                            bytes: 50,
                            name: wide("x"),
                            is_dir: false,
                        },
                        NestedItem {
                            id: c2,
                            bytes: 30,
                            name: wide("y"),
                            is_dir: false,
                        },
                    ],
                );
            }
            items.push(NestedItem {
                id,
                bytes,
                name: wide(&name),
                is_dir,
            });
        }
        let key = nested_key(root, 1600.0, 1200.0);
        let config = NestedConfig {
            max_tiles: 60,
            top_level_max: 20,
            ..NestedConfig::default()
        };
        let mut calls = Vec::new();
        let snapshot = run_nested(key, &items, config, None, &children, &mut calls);
        assert_eq!(snapshot.top_level().len(), 20);
        let other = snapshot.other().expect("other group");
        assert_eq!(other.members.len(), 21);
        assert!(snapshot.tiles().iter().any(|tile| tile.depth == 1));
        assert!(snapshot.tiles().len() <= 60);
        assert_eq!(calls.len(), 10);
    }

    fn children_count(children: &HashMap<NodeId, Vec<NestedItem>>, id: NodeId) -> usize {
        children.get(&id).map_or(0, |list| {
            list.iter().filter(|child| child.bytes > 0).count()
        })
    }

    #[test]
    fn nested_preflight_skips_children_fetch_when_budget_is_small() {
        let sample = nested_sample();
        let key = nested_key(sample.root, 1600.0, 1200.0);
        let config = NestedConfig {
            max_tiles: 4,
            ..nested_depth_config()
        };

        let mut baseline_calls = Vec::new();
        let baseline = run_nested(
            key,
            &sample.items,
            config,
            None,
            &sample.children,
            &mut baseline_calls,
        );
        assert_eq!(baseline.tiles().len(), 2);
        // Without the preflight the callback still ran for A before the budget
        // check rejected its three children.
        assert_eq!(baseline_calls, vec![sample.a]);

        let mut fetch_calls = Vec::new();
        let mut count_calls = Vec::new();
        let mut children_of = |id: NodeId| {
            fetch_calls.push(id);
            sample.children.get(&id).cloned().unwrap_or_default()
        };
        let mut count_positive = |id: NodeId| {
            count_calls.push(id);
            children_count(&sample.children, id)
        };
        let preflighted = compute_nested_layout_with_count(
            key,
            &sample.items,
            config,
            None,
            &mut children_of,
            &mut count_positive,
        );
        assert_eq!(preflighted, baseline);
        assert_eq!(count_calls, vec![sample.a]);
        assert!(
            fetch_calls.is_empty(),
            "preflight must skip children_of: {fetch_calls:?}"
        );

        // Unknown counts disable the preflight and keep the old behavior.
        let mut fetch_calls = Vec::new();
        let mut children_of = |id: NodeId| {
            fetch_calls.push(id);
            sample.children.get(&id).cloned().unwrap_or_default()
        };
        let unknown = compute_nested_layout_with_count(
            key,
            &sample.items,
            config,
            None,
            &mut children_of,
            &mut |_| usize::MAX,
        );
        assert_eq!(unknown, baseline);
        assert_eq!(fetch_calls, vec![sample.a]);

        // A child count fitting in the remaining budget still fetches children.
        let config_fit = NestedConfig {
            max_tiles: 5,
            ..nested_depth_config()
        };
        let mut baseline_calls = Vec::new();
        let baseline_fit = run_nested(
            key,
            &sample.items,
            config_fit,
            None,
            &sample.children,
            &mut baseline_calls,
        );
        assert_eq!(baseline_fit.tiles().len(), 5);
        assert_eq!(baseline_calls, vec![sample.a]);

        let mut fetch_calls = Vec::new();
        let mut count_calls = Vec::new();
        let mut children_of = |id: NodeId| {
            fetch_calls.push(id);
            sample.children.get(&id).cloned().unwrap_or_default()
        };
        let mut count_positive = |id: NodeId| {
            count_calls.push(id);
            children_count(&sample.children, id)
        };
        let fitted = compute_nested_layout_with_count(
            key,
            &sample.items,
            config_fit,
            None,
            &mut children_of,
            &mut count_positive,
        );
        assert_eq!(fitted, baseline_fit);
        assert_eq!(fetch_calls, vec![sample.a]);
        assert_eq!(count_calls, vec![sample.a]);
    }

    #[test]
    fn borrowed_nested_layout_matches_owned() {
        let sample = nested_sample();
        let key = nested_key(sample.root, 1600.0, 1200.0);
        let borrowed: Vec<NestedItemRef<'_>> = sample
            .items
            .iter()
            .map(|item| NestedItemRef {
                id: item.id,
                bytes: item.bytes,
                name: &item.name,
                is_dir: item.is_dir,
            })
            .collect();
        let configs = [
            nested_depth_config(),
            NestedConfig {
                max_tiles: 2,
                ..nested_depth_config()
            },
            NestedConfig {
                max_tiles: 4,
                ..nested_depth_config()
            },
            NestedConfig {
                max_tiles: 5,
                ..nested_depth_config()
            },
            NestedConfig {
                max_tiles: 5,
                top_level_max: 1,
                ..nested_depth_config()
            },
            NestedConfig {
                max_tiles: 10,
                max_depth: 1,
                ..nested_depth_config()
            },
            NestedConfig {
                max_tiles: 10,
                max_depth: 0,
                ..nested_depth_config()
            },
            NestedConfig {
                max_tiles: 2000,
                top_level_max: 1,
                max_depth: 3,
                ..nested_depth_config()
            },
        ];
        for config in configs {
            let mut expected_calls = Vec::new();
            let expected = run_nested(
                key,
                &sample.items,
                config,
                Some(sample.a),
                &sample.children,
                &mut expected_calls,
            );
            for shift in 0..sample.items.len() {
                let mut rotated: Vec<NestedItemRef<'_>> = borrowed.clone();
                rotated.rotate_left(shift);
                let reversed = shift % 2 == 1;
                if reversed {
                    rotated.reverse();
                }
                let mut calls = Vec::new();
                let mut children_of = |id: NodeId| {
                    calls.push(id);
                    let mut list = sample.children.get(&id).cloned().unwrap_or_default();
                    if reversed {
                        list.reverse();
                    }
                    list
                };
                let actual = compute_nested_layout_borrowed(
                    key,
                    &rotated,
                    config,
                    Some(sample.a),
                    &mut children_of,
                );
                assert_eq!(actual, expected, "config {config:?} shift {shift}");
                assert_eq!(calls, expected_calls);
            }

            // The counting borrowed variant produces the same layout.
            let mut calls = Vec::new();
            let mut children_of = |id: NodeId| {
                calls.push(id);
                sample.children.get(&id).cloned().unwrap_or_default()
            };
            let counted = compute_nested_layout_borrowed_with_count(
                key,
                &borrowed,
                config,
                Some(sample.a),
                &mut children_of,
                &mut |id| children_count(&sample.children, id),
            );
            assert_eq!(counted, expected, "config {config:?}");
        }
    }

    #[test]
    fn borrowed_nested_layout_matches_owned_with_other_group() {
        let mut tree = Tree::new();
        let root = tree.root();
        let mut items = Vec::new();
        let mut children = HashMap::new();
        for index in 0..30u128 {
            let name = format!("d{index:02}");
            let bytes = 1000 - index;
            let is_dir = index % 2 == 0;
            let id = if is_dir {
                tree.add_dir(root, &wide(&name))
            } else {
                tree.add_file(root, &wide(&name), Some(bytes as u64))
            };
            if is_dir {
                let c1 = tree.add_file(id, &wide("x"), Some(60));
                let c2 = tree.add_file(id, &wide("y"), Some(40));
                children.insert(
                    id,
                    vec![
                        NestedItem {
                            id: c1,
                            bytes: 60,
                            name: wide("x"),
                            is_dir: false,
                        },
                        NestedItem {
                            id: c2,
                            bytes: 40,
                            name: wide("y"),
                            is_dir: false,
                        },
                    ],
                );
            }
            items.push(NestedItem {
                id,
                bytes,
                name: wide(&name),
                is_dir,
            });
        }
        let key = nested_key(root, 1600.0, 1200.0);
        let config = NestedConfig {
            max_tiles: 80,
            top_level_max: 12,
            ..NestedConfig::default()
        };
        let mut calls = Vec::new();
        let expected = run_nested(key, &items, config, None, &children, &mut calls);
        assert!(expected.other().is_some());
        let borrowed: Vec<NestedItemRef<'_>> = items
            .iter()
            .map(|item| NestedItemRef {
                id: item.id,
                bytes: item.bytes,
                name: &item.name,
                is_dir: item.is_dir,
            })
            .collect();
        for shift in 0..borrowed.len() {
            let mut rotated = borrowed.clone();
            rotated.rotate_left(shift);
            if shift % 2 == 1 {
                rotated.reverse();
            }
            let mut calls = Vec::new();
            let mut children_of = |id: NodeId| {
                calls.push(id);
                children.get(&id).cloned().unwrap_or_default()
            };
            let actual = compute_nested_layout_borrowed_with_count(
                key,
                &rotated,
                config,
                None,
                &mut children_of,
                &mut |id| children_count(&children, id),
            );
            assert_eq!(actual.tiles(), expected.tiles(), "shift {shift}");
            assert_eq!(actual.other(), expected.other(), "shift {shift}");
            assert_eq!(actual, expected, "shift {shift}");
        }
    }
}
