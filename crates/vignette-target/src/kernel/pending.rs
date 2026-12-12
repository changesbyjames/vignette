//! `<Pending>` boundaries, resolved per target: a port of `presentPending` in
//! `packages/vignette/src/target/pending.ts`. Every function here is pure; nothing depends on time.

use std::collections::{HashMap, HashSet};

use crate::stream::{Item, PendingBoundary, PendingHold, Snapshot, SnapshotScene, Source};

/// Whether a target's medium has drawn a source: `Ready` once it has, `Loading` until then, and
/// `Failed` when its plugin failed, so it never will.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceReadiness {
    /// The medium has drawn it.
    Ready,
    /// Not drawn yet.
    Loading,
    /// Its plugin failed.
    Failed,
}

/// What a boundary shows: its content's items and the sources they place.
#[derive(Debug, Clone)]
pub struct Content {
    /// The content's identity: the IDs of the sources it places, in order.
    key: String,
    items: Vec<Item>,
    sources: Vec<Source>,
}

/// What a target remembers about each boundary between snapshots, by `<scene>/<boundary>`: the
/// content whose items are visible, which is from an earlier snapshot while it is held. Empty for
/// a show without `<Pending>`.
pub type PendingState = HashMap<String, Content>;

/// What a target should render now.
#[derive(Debug)]
pub struct Presentation {
    /// What each boundary shows, for the next call.
    pub state: PendingState,
    /// The snapshot to hand the medium, with no boundaries left in it: held content still placed
    /// over the new content that is not ready yet, and each fallback placed, hidden unless it
    /// shows. `None` when the snapshot has no boundaries, so it is rendered as it is.
    pub snapshot: Option<Snapshot>,
    /// The sources whose readiness decides a boundary: the content of every boundary.
    pub watched: HashSet<String>,
    /// Changes exactly when a boundary shows something else, so an unchanged one need not render.
    pub signature: String,
}

/// What one boundary contributes to its scene.
struct BoundaryOutput {
    /// `<scene>/<boundary>`.
    key: String,
    shown: Content,
    items: Vec<Item>,
    /// Sources of held content, which the snapshot may no longer have.
    held: Vec<Source>,
    /// The sources the boundary waits on.
    watched: Vec<String>,
    signature: String,
}

/// What one call of [`present_pending`] reads, and collects across scenes.
struct Pass<'a, R> {
    previous: &'a PendingState,
    sources: HashMap<&'a str, &'a Source>,
    readiness: R,
    outputs: Vec<BoundaryOutput>,
}

/// Decides, for one target, what each `<Pending>` boundary of `snapshot` shows, from the content
/// the boundary showed last and the readiness of its content's sources.
///
/// - The fallback shows exactly while a source of the content is not ready.
/// - With `hold: "previous"`, when the content becomes a different source from the one shown, the
///   shown one is kept, stacked over the new one, until every source of the new content is ready;
///   then it goes. The new content is visible beneath it all along, because a medium draws what it
///   shows (an OBS media source decodes only once placed). A source that fails ends the hold.
/// - A held item whose source the new snapshot places elsewhere in the scene is let go, because a
///   scene shows a source once.
pub fn present_pending(
    previous: &PendingState,
    snapshot: &Snapshot,
    readiness: impl Fn(&str) -> SourceReadiness,
) -> Presentation {
    if snapshot.scenes.iter().all(|scene| scene.pending.is_empty()) {
        return Presentation {
            state: HashMap::new(),
            snapshot: None,
            watched: HashSet::new(),
            signature: String::new(),
        };
    }
    let mut pass = Pass {
        previous,
        sources: snapshot.sources.iter().map(|source| (source.id.as_str(), source)).collect(),
        readiness,
        outputs: Vec::new(),
    };
    let scenes: Vec<SnapshotScene> = snapshot.scenes.iter().map(|scene| present_scene(scene, &mut pass)).collect();
    // Held sources left the snapshot; one it still has stays as the snapshot has it.
    let mut sources = snapshot.sources.clone();
    let mut added = HashSet::new();
    for output in &pass.outputs {
        for source in &output.held {
            if !pass.sources.contains_key(source.id.as_str()) && added.insert(source.id.clone()) {
                sources.push(source.clone());
            }
        }
    }
    let watched = pass.outputs.iter().flat_map(|output| output.watched.iter().cloned()).collect();
    let signature =
        pass.outputs.iter().map(|output| format!("{}={}", output.key, output.signature)).collect::<Vec<_>>().join(";");
    let state = pass.outputs.into_iter().map(|output| (output.key, output.shown)).collect();
    let mut presented = snapshot.clone();
    presented.scenes = scenes;
    presented.sources = sources;
    Presentation { state, snapshot: Some(presented), watched, signature }
}

/// A scene with each of its boundaries resolved into plain items; unchanged without any.
fn present_scene<R: Fn(&str) -> SourceReadiness>(scene: &SnapshotScene, pass: &mut Pass<'_, R>) -> SnapshotScene {
    if scene.pending.is_empty() {
        return scene.clone();
    }
    let placed = placed_sources(scene);
    let mut outputs = Vec::with_capacity(scene.pending.len());
    for boundary in &scene.pending {
        let key = format!("{}/{}", scene.id, boundary.id);
        let target = content_of(scene, boundary, &pass.sources);
        let output = present_boundary(key, boundary, target, &placed, pass);
        outputs.push(output);
    }
    let items = stack(scene, &outputs);
    pass.outputs.extend(outputs);
    SnapshotScene { id: scene.id.clone(), items, audio: scene.audio.clone(), pending: Vec::new() }
}

/// Every source the scene's own snapshot places: by its items, and by its boundaries' fallbacks.
fn placed_sources(scene: &SnapshotScene) -> HashSet<&str> {
    scene
        .items
        .iter()
        .chain(scene.pending.iter().flat_map(|boundary| boundary.fallback.iter()))
        .map(|item| item.source_id.as_str())
        .collect()
}

/// The boundary's content in this snapshot.
fn content_of(scene: &SnapshotScene, boundary: &PendingBoundary, sources: &HashMap<&str, &Source>) -> Content {
    let ids: HashSet<&str> = boundary.content.iter().map(String::as_str).collect();
    let items: Vec<Item> = scene.items.iter().filter(|item| ids.contains(item.id.as_str())).cloned().collect();
    let mut placed: Vec<&str> = Vec::new();
    for item in &items {
        if !placed.contains(&item.source_id.as_str()) {
            placed.push(&item.source_id);
        }
    }
    Content {
        key: placed.join(","),
        sources: placed.iter().filter_map(|id| sources.get(id).map(|source| (*source).clone())).collect(),
        items,
    }
}

/// The scene's items with each boundary's items in place of its content, at its `at`.
fn stack(scene: &SnapshotScene, outputs: &[BoundaryOutput]) -> Vec<Item> {
    let content: HashSet<&str> =
        scene.pending.iter().flat_map(|boundary| boundary.content.iter().map(String::as_str)).collect();
    let mut items = Vec::new();
    for index in 0..=scene.items.len() {
        // Each boundary's items go in at its `at`; the content items they replace are skipped.
        for (boundary, output) in scene.pending.iter().zip(outputs) {
            if usize::try_from(boundary.at).unwrap_or(usize::MAX).min(scene.items.len()) == index {
                items.extend(output.items.iter().cloned());
            }
        }
        if let Some(item) = scene.items.get(index)
            && !content.contains(item.id.as_str())
        {
            items.push(item.clone());
        }
    }
    items
}

/// One boundary, back to front: the new content, the kept items of held content over it, and the
/// fallback, hidden unless the content is loading.
fn present_boundary<R: Fn(&str) -> SourceReadiness>(
    key: String,
    boundary: &PendingBoundary,
    target: Content,
    placed: &HashSet<&str>,
    pass: &Pass<'_, R>,
) -> BoundaryOutput {
    let states: Vec<SourceReadiness> = target.sources.iter().map(|source| (pass.readiness)(&source.id)).collect();
    let loading = states.iter().any(|state| *state != SourceReadiness::Ready);
    let holds = loading && boundary.hold == PendingHold::Previous && !states.contains(&SourceReadiness::Failed);
    let shown = pass.previous.get(&key);
    let held = if holds && shown.is_some_and(|shown| shown.key != target.key) { kept_of(shown, placed) } else { None };
    let mut items = target.items.clone();
    if let Some(held) = &held {
        items.extend(held.items.iter().map(held_item));
    }
    items.extend(boundary.fallback.iter().map(|item| if loading { item.clone() } else { hidden(item) }));
    let signature = format!("{}|{}|{loading}", target.key, held.as_ref().map_or("", |held| held.key.as_str()));
    BoundaryOutput {
        key,
        held: held_sources(held.as_ref()),
        watched: target.sources.iter().map(|source| source.id.clone()).collect(),
        shown: held.unwrap_or(target),
        items,
        signature,
    }
}

/// The sources of the held content's kept items.
fn held_sources(held: Option<&Content>) -> Vec<Source> {
    let Some(held) = held else { return Vec::new() };
    let kept: HashSet<&str> = held.items.iter().map(|item| item.source_id.as_str()).collect();
    held.sources.iter().filter(|source| kept.contains(source.id.as_str())).cloned().collect()
}

/// The shown content with only the items that can be kept: those whose source the new snapshot
/// places nowhere else in the scene. `None` when nothing of it can be.
fn kept_of(shown: Option<&Content>, placed: &HashSet<&str>) -> Option<Content> {
    let shown = shown?;
    let items: Vec<Item> =
        shown.items.iter().filter(|item| !placed.contains(item.source_id.as_str())).cloned().collect();
    (!items.is_empty()).then(|| Content { key: shown.key.clone(), items, sources: shown.sources.clone() })
}

/// A held item under an ID of its own, because the content replacing it is usually the same layer
/// and so has the same item ID. `~` is in no layer ID, and media match an item by its source.
fn held_item(item: &Item) -> Item {
    Item { id: format!("{}~held", item.id), ..item.clone() }
}

fn hidden(item: &Item) -> Item {
    Item { visible: false, ..item.clone() }
}
