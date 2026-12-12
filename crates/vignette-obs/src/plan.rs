//! The planner: turns a desired snapshot and one observation of OBS into a dependency-ordered plan,
//! or the problems that make it unsafe to converge. Pure: no I/O, no time. A port of
//! `packages/vignette/src/obs/planner.ts`, operation for operation.

use std::collections::{HashMap, HashSet};

use crate::audio::{DesiredAudio, default_mix, desired_audio, obs_default_audio, obs_filter};
use crate::json::{JsonObject, contains, number};
use crate::model::{
    AudioChange, ManagedIndex, ObsAudioState, ObservedFilter, ObservedInput, ObservedScene, ObservedSceneItem,
    ObservedState, Operation, OperationKind, Phase, PlacementRef, Plan, validate_dependencies,
};
use crate::naming::{
    managed_filter_name, managed_scene_name, managed_source_name, parse_managed_name, registry_scene_name,
};
use crate::plugin::ObsInput;
use crate::stream::{
    ContentAlignment, ContentPlacement, Fit, HorizontalAlignment, Insets, Item, Mix, Rect, Size, Snapshot,
    SnapshotScene, Source, VerticalAlignment,
};

/// What the planner converges.
#[derive(Debug, Clone, Copy)]
pub struct PlannerInput<'a> {
    /// The snapshot to converge.
    pub desired: &'a Snapshot,
    /// One observation of OBS.
    pub observed: &'a ObservedState,
    /// The input each live handle's source becomes, by source ID. A source without one is still
    /// preparing (or failed): its existing input and items are left as they are.
    pub inputs: &'a HashMap<String, ObsInput>,
    /// The `activeScene` of the last settled snapshot; the program scene is set only on change.
    pub settled_active_scene: Option<&'a str>,
    /// Whether to set the program scene to the active scene. `false` for a show something else
    /// puts on air, such as a stack.
    pub program: bool,
}

/// Plans an update: create the registry, scenes and inputs, place and transform items, set the
/// program scene (unless `program` is false), then remove what is gone. Only resources in `vignette/<show>` are addressed.
pub fn plan(input: PlannerInput<'_>) -> Result<Plan, Vec<String>> {
    let mut planning = Planning {
        input,
        show: &input.desired.id,
        managed: ManagedIndex::of(input.observed),
        sources: input.desired.sources.iter().map(|source| (source.id.as_str(), source)).collect(),
        mix: input.desired.mix.clone().unwrap_or_else(default_mix),
        operations: Vec::new(),
        problems: Vec::new(),
        scene_creates: HashMap::new(),
        input_creates: HashMap::new(),
        matched: HashSet::new(),
        registry_create: None,
    };
    planning.check_preconditions();
    planning.plan_scenes();
    for source in &input.desired.sources {
        planning.plan_input(source);
    }
    for scene in &input.desired.scenes {
        planning.plan_scene_items(scene);
    }
    if input.program {
        planning.plan_program_scene();
    }
    if planning.managed.duplicate_placements.is_empty() {
        planning.prune();
    }
    planning.problems.extend(validate_dependencies(&planning.operations));
    if !planning.problems.is_empty() {
        return Err(planning.problems);
    }
    Ok(Plan { show: planning.show.to_owned(), revision: input.desired.revision, operations: planning.operations })
}

struct Planning<'a> {
    input: PlannerInput<'a>,
    show: &'a str,
    managed: ManagedIndex,
    sources: HashMap<&'a str, &'a Source>,
    mix: Mix,
    operations: Vec<Operation>,
    problems: Vec<String>,
    /// Create keys by scene ID, for scenes this plan creates.
    scene_creates: HashMap<String, String>,
    /// Create keys by source ID, for inputs this plan creates.
    input_creates: HashMap<String, String>,
    /// Observed items a desired layer still places, as `sceneUuid:sceneItemId`.
    matched: HashSet<String>,
    registry_create: Option<String>,
}

/// One desired item as it will exist after the placements phase.
struct PresentItem {
    item_id: String,
    placement: PlacementRef,
    depends_on: Vec<String>,
    /// The observed item's index; `None` for an item this plan creates.
    observed_index: Option<f64>,
}

/// OBS keeps volume as a multiplier, so dB within this of the desired value is converged.
const VOLUME_TOLERANCE_DB: f64 = 0.05;
/// Balance within this of the desired value is converged.
const BALANCE_TOLERANCE: f64 = 0.001;

impl<'a> Planning<'a> {
    fn push(&mut self, key: String, phase: Phase, depends_on: Vec<String>, destructive: bool, kind: OperationKind) {
        self.operations.push(Operation { key, phase, depends_on, destructive, kind });
    }

    /// Requests OBS lacks, a foreign observation, name collisions and ambiguous items block a plan.
    fn check_preconditions(&mut self) {
        let observed = self.input.observed;
        for request in &observed.missing_requests {
            self.problems.push(format!("OBS does not expose required request '{request}'."));
        }
        if observed.show != self.show {
            self.problems.push(format!("Observed OBS state is for show '{}', not '{}'.", observed.show, self.show));
        }
        // Scenes and inputs share one name space in OBS, so a scene and a source may not share an ID.
        for scene in &self.input.desired.scenes {
            if self.sources.contains_key(scene.id.as_str()) {
                self.problems.push(format!(
                    "Scene '{}' and source '{}' would both be named '{}' in OBS.",
                    scene.id,
                    scene.id,
                    managed_scene_name(self.show, &scene.id)
                ));
            }
        }
        for duplicate in &self.managed.duplicate_placements {
            let ids: Vec<String> =
                duplicate.scene_item_ids.iter().map(|id| crate::json::js_number_string(*id)).collect();
            self.problems.push(format!(
                "OBS places source '{}' more than once in managed scene '{}' (items {}); remove the extra items.",
                duplicate.source_uuid,
                duplicate.scene_uuid,
                ids.join(", ")
            ));
        }
    }

    /// Creates the registry scene and every desired scene OBS lacks.
    fn plan_scenes(&mut self) {
        if self.managed.registry.is_none() {
            let key = "scene:create:registry".to_owned();
            self.registry_create = Some(key.clone());
            let scene_name = registry_scene_name(self.show);
            self.push(key, Phase::Scenes, Vec::new(), false, OperationKind::CreateScene { scene_name });
        }
        for scene in &self.input.desired.scenes {
            if self.managed.scenes.contains_key(&scene.id) {
                continue;
            }
            let key = format!("scene:create:{}", scene.id);
            self.scene_creates.insert(scene.id.clone(), key.clone());
            let scene_name = managed_scene_name(self.show, &scene.id);
            self.push(key, Phase::Scenes, Vec::new(), false, OperationKind::CreateScene { scene_name });
        }
    }

    /// Creates the source's input, or converges its settings, audio and managed filters. A source
    /// without a live handle keeps whatever input it has. An input of the wrong kind is a problem:
    /// replacing it would lose the filters an operator added.
    fn plan_input(&mut self, source: &Source) {
        let Some(handle) = self.input.inputs.get(&source.id) else { return };
        let observed_state = self.input.observed;
        if !observed_state.input_kinds.contains(&handle.kind) {
            self.problems.push(format!("OBS has no input kind '{}' for source '{}'.", handle.kind, source.id));
            return;
        }
        let observed = self.managed.inputs.get(&source.id).cloned();
        if let Some(observed) = &observed
            && observed.input_kind != handle.kind
        {
            self.problems.push(format!(
                "Input '{}' is a '{}', but source '{}' needs a '{}'. Remove it in OBS to let it be recreated.",
                observed.input_name, observed.input_kind, source.id, handle.kind
            ));
            return;
        }
        match &observed {
            None => {
                let key = format!("input:create:{}", source.id);
                self.input_creates.insert(source.id.clone(), key.clone());
                let depends_on = self.registry_create.iter().cloned().collect();
                self.push(
                    key,
                    Phase::Inputs,
                    depends_on,
                    false,
                    OperationKind::CreateInput {
                        source_id: source.id.clone(),
                        input_name: managed_source_name(self.show, &source.id),
                        input_kind: handle.kind.clone(),
                        input_settings: handle.settings.clone(),
                    },
                );
            }
            Some(observed) if !contains(&observed.input_settings, &handle.settings) => {
                self.push(
                    format!("input:settings:{}", source.id),
                    Phase::Settings,
                    Vec::new(),
                    false,
                    OperationKind::SetInputSettings {
                        source_id: source.id.clone(),
                        input_settings: handle.settings.clone(),
                    },
                );
            }
            Some(_) => {}
        }
        if !handle.audio {
            return;
        }
        self.plan_audio(source, observed.as_ref());
        self.plan_filters(source, observed.as_ref());
    }

    /// Converges each part of the input's audio that differs from the source's channel. A new
    /// input starts with OBS's defaults; an existing one whose audio OBS did not report has none.
    fn plan_audio(&mut self, source: &Source, observed: Option<&ObservedInput>) {
        let current = match observed {
            None => obs_default_audio(),
            Some(observed) => match &observed.audio {
                Some(audio) => audio.clone(),
                None => return,
            },
        };
        let create = self.input_creates.get(&source.id).cloned();
        for change in audio_changes(&desired_audio(source.audio.as_ref(), &self.mix), &current) {
            self.push(
                format!("input:audio:{}:{}", change.field(), source.id),
                Phase::Audio,
                create.iter().cloned().collect(),
                false,
                OperationKind::SetInputAudio { source_id: source.id.clone(), change },
            );
        }
    }

    /// Converges the input's managed filters to the channel's, in order: removes those the channel
    /// no longer has (or whose kind changed), adds the missing ones after every other filter,
    /// converges settings, then restacks the managed filters when their order is wrong. Filters
    /// an operator added are never touched. A new input has no filters; an existing one whose
    /// filters OBS did not list is left alone.
    fn plan_filters(&mut self, source: &Source, observed: Option<&ObservedInput>) {
        let current: Vec<ObservedFilter> = match observed {
            None => Vec::new(),
            Some(observed) => match &observed.filters {
                Some(filters) => filters.clone(),
                None => return,
            },
        };
        let desired: Vec<DesiredFilter> = source
            .audio
            .as_ref()
            .map(|audio| audio.filters.as_slice())
            .unwrap_or_default()
            .iter()
            .map(|filter| {
                let (id, obs) = obs_filter(filter);
                DesiredFilter {
                    filter_name: managed_filter_name(self.show, id),
                    filter_kind: obs.filter_kind.to_owned(),
                    filter_settings: obs.filter_settings,
                }
            })
            .collect();
        let kept = self.kept_filters(&source.id, &current, &desired);
        for filter in &desired {
            match kept.iter().find(|(name, _)| *name == filter.filter_name) {
                None => self.push_filter(&source.id, FilterStep::Create(filter.clone())),
                Some((_, existing)) if !contains(&existing.filter_settings, &filter.filter_settings) => {
                    self.push_filter(&source.id, FilterStep::Settings(filter.clone()));
                }
                Some(_) => {}
            }
        }
        if filters_ordered(&desired, &kept) {
            return;
        }
        for (index, filter) in desired.iter().enumerate() {
            self.push_filter(&source.id, FilterStep::Index(filter.filter_name.clone(), index as f64));
        }
    }

    /// The input's managed filters that stay, by name; removes the others.
    fn kept_filters(
        &mut self,
        source_id: &str,
        current: &[ObservedFilter],
        desired: &[DesiredFilter],
    ) -> Vec<(String, ObservedFilter)> {
        let mut kept: Vec<(String, ObservedFilter)> = Vec::new();
        for filter in current {
            // Skip an operator's filter; keep a managed one of the wanted kind; remove the rest.
            if parse_managed_name(&filter.filter_name, self.show).and_then(|name| name.id).is_none() {
                continue;
            }
            let want = desired.iter().find(|wanted| wanted.filter_name == filter.filter_name);
            if want.is_some_and(|want| want.filter_kind == filter.filter_kind) {
                match kept.iter_mut().find(|(name, _)| *name == filter.filter_name) {
                    Some(entry) => entry.1 = filter.clone(),
                    None => kept.push((filter.filter_name.clone(), filter.clone())),
                }
            } else {
                self.push_filter(source_id, FilterStep::Remove(filter.filter_name.clone()));
            }
        }
        kept
    }

    /// Adds one filter operation; creating one waits for its input when this plan creates it.
    fn push_filter(&mut self, source_id: &str, step: FilterStep) {
        let depends_on: Vec<String> = self.input_creates.get(source_id).cloned().into_iter().collect();
        let source_id = source_id.to_owned();
        let (name, kind) = match step {
            FilterStep::Remove(filter_name) => {
                ("remove", OperationKind::RemoveFilter { source_id: source_id.clone(), filter_name })
            }
            FilterStep::Create(filter) => (
                "create",
                OperationKind::CreateFilter {
                    source_id: source_id.clone(),
                    filter_name: filter.filter_name,
                    filter_kind: filter.filter_kind,
                    filter_settings: filter.filter_settings,
                },
            ),
            FilterStep::Settings(filter) => (
                "settings",
                OperationKind::SetFilterSettings {
                    source_id: source_id.clone(),
                    filter_name: filter.filter_name,
                    filter_settings: filter.filter_settings,
                },
            ),
            FilterStep::Index(filter_name, filter_index) => {
                ("index", OperationKind::SetFilterIndex { source_id: source_id.clone(), filter_name, filter_index })
            }
        };
        let filter_name = match &kind {
            OperationKind::RemoveFilter { filter_name, .. }
            | OperationKind::CreateFilter { filter_name, .. }
            | OperationKind::SetFilterSettings { filter_name, .. }
            | OperationKind::SetFilterIndex { filter_name, .. } => filter_name.clone(),
            _ => unreachable!("filter steps are filter operations"),
        };
        self.push(
            format!("filter:{name}:{source_id}:{filter_name}"),
            Phase::Filters,
            depends_on,
            name == "remove",
            kind,
        );
    }

    /// Matches each item to the one observed item of its source in the scene, or creates it, then
    /// converges transforms, stacking order and visibility. Items of sources without a handle
    /// keep their observed item untouched.
    fn plan_scene_items(&mut self, scene: &SnapshotScene) {
        let observed_scene = self.managed.scenes.get(&scene.id).cloned();
        let mut present = Vec::new();
        for item in &scene.items {
            // Mark the observed item as still placed even when the source has no handle to converge it.
            let observed_input = self.managed.inputs.get(&item.source_id).cloned();
            let observed_item = self.find_observed_item(observed_scene.as_ref(), observed_input.as_ref());
            if let (Some(observed_scene), Some(observed_item)) = (&observed_scene, &observed_item) {
                self.matched.insert(item_identity(&observed_scene.scene_uuid, observed_item.scene_item_id));
            }
            let Some(source) = self.sources.get(item.source_id.as_str()).copied() else { continue };
            if !self.input.inputs.contains_key(&item.source_id) {
                continue;
            }
            let entry = match (&observed_scene, &observed_item) {
                (Some(observed_scene), Some(observed_item)) => existing_item(&item.id, observed_scene, observed_item),
                _ => self.create_item(scene, &item.id, &item.source_id),
            };
            self.plan_item_properties(scene, &entry, item, &source.size, observed_item.as_ref());
            present.push(entry);
        }
        self.plan_order(scene, &present);
        for source_id in &scene.audio {
            self.plan_audio_item(scene, source_id);
        }
    }

    /// Places a source with no picture as an enabled item one pixel outside the canvas, which OBS
    /// mixes while the scene is on program. It is not stacked among the scene's items.
    fn plan_audio_item(&mut self, scene: &SnapshotScene, source_id: &str) {
        let observed_scene = self.managed.scenes.get(&scene.id).cloned();
        let observed_input = self.managed.inputs.get(source_id).cloned();
        let observed_item = self.find_observed_item(observed_scene.as_ref(), observed_input.as_ref());
        // Layer IDs are stable IDs, which never contain ':', so this cannot collide with one.
        let layer_id = format!("audio:{source_id}");
        let entry = match (&observed_scene, &observed_item) {
            (Some(observed_scene), Some(observed_item)) => {
                self.matched.insert(item_identity(&observed_scene.scene_uuid, observed_item.scene_item_id));
                if !self.input.inputs.contains_key(source_id) {
                    return;
                }
                existing_item(&layer_id, observed_scene, observed_item)
            }
            _ => {
                if !self.input.inputs.contains_key(source_id) || !self.sources.contains_key(source_id) {
                    return;
                }
                self.create_item(scene, &layer_id, source_id)
            }
        };
        let transform = pictureless_transform();
        let observed_transform =
            observed_item.as_ref().and_then(|item| item.scene_item_transform.clone()).unwrap_or_default();
        if !contains(&observed_transform, &transform) {
            self.push(
                format!("placement:transform:{}:{layer_id}", scene.id),
                Phase::Transforms,
                entry.depends_on.clone(),
                false,
                OperationKind::SetTransform { placement: entry.placement.clone(), transform },
            );
        }
        if observed_item.as_ref().is_some_and(|item| item.scene_item_enabled) {
            return;
        }
        self.push(
            format!("placement:enabled:{}:{layer_id}", scene.id),
            Phase::Enable,
            entry.depends_on,
            false,
            OperationKind::SetEnabled { placement: entry.placement, enabled: true },
        );
    }

    fn create_item(&mut self, scene: &SnapshotScene, layer_id: &str, source_id: &str) -> PresentItem {
        let key = format!("placement:create:{}:{layer_id}", scene.id);
        let depends_on = [self.scene_creates.get(&scene.id), self.input_creates.get(source_id)]
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        self.push(
            key.clone(),
            Phase::Placements,
            depends_on,
            false,
            OperationKind::CreatePlacement {
                scene_id: scene.id.clone(),
                layer_id: layer_id.to_owned(),
                source_id: source_id.to_owned(),
            },
        );
        PresentItem {
            item_id: layer_id.to_owned(),
            placement: PlacementRef::Created { scene_id: scene.id.clone(), layer_id: layer_id.to_owned() },
            depends_on: vec![key],
            observed_index: None,
        }
    }

    /// Converges the item's transform and visibility; OBS items have no opacity, so it is ignored.
    fn plan_item_properties(
        &mut self,
        scene: &SnapshotScene,
        entry: &PresentItem,
        item: &Item,
        source_size: &Size,
        observed: Option<&ObservedSceneItem>,
    ) {
        let transform = to_obs_transform(item, source_size, self.input.observed.crop_to_bounds);
        let observed_transform =
            observed.and_then(|observed| observed.scene_item_transform.clone()).unwrap_or_default();
        if observed.is_none() || !contains(&observed_transform, &transform) {
            self.push(
                format!("placement:transform:{}:{}", scene.id, item.id),
                Phase::Transforms,
                entry.depends_on.clone(),
                false,
                OperationKind::SetTransform { placement: entry.placement.clone(), transform },
            );
        }
        // Created items start disabled, so a visible one is always enabled.
        let change = match observed {
            None => item.visible,
            Some(observed) => observed.scene_item_enabled != item.visible,
        };
        if change {
            self.push(
                format!("placement:enabled:{}:{}", scene.id, item.id),
                Phase::Enable,
                entry.depends_on.clone(),
                false,
                OperationKind::SetEnabled { placement: entry.placement.clone(), enabled: item.visible },
            );
        }
    }

    /// Restacks the scene only when its items' relative order is wrong. New items are added on top
    /// in desired order, so the order is right when observed indices increase and no observed item
    /// comes after a new one.
    fn plan_order(&mut self, scene: &SnapshotScene, present: &[PresentItem]) {
        let mut previous = f64::NEG_INFINITY;
        let mut created = false;
        let mut ordered = true;
        for entry in present {
            match entry.observed_index {
                None => created = true,
                Some(index) => {
                    ordered = ordered && !created && index > previous;
                    previous = index;
                }
            }
        }
        if ordered {
            return;
        }
        for (index, entry) in present.iter().enumerate() {
            self.push(
                format!("placement:order:{}:{}", scene.id, entry.item_id),
                Phase::Ordering,
                entry.depends_on.clone(),
                false,
                OperationKind::SetOrder { placement: entry.placement.clone(), scene_item_index: index as f64 },
            );
        }
    }

    /// Sets the program scene when `activeScene` changed since the last settled snapshot.
    fn plan_program_scene(&mut self) {
        let Some(active) = self.input.desired.active_scene.as_deref() else { return };
        if Some(active) == self.input.settled_active_scene {
            return;
        }
        if self.input.observed.program_scene_name.as_deref() == Some(managed_scene_name(self.show, active).as_str()) {
            return;
        }
        let depends_on = self.scene_creates.get(active).cloned().into_iter().collect();
        self.push(
            format!("program:{active}"),
            Phase::Program,
            depends_on,
            false,
            OperationKind::SetProgramScene { scene_id: active.to_owned() },
        );
    }

    /// Reuses an observed item only when exactly one item of the input is in the scene.
    fn find_observed_item(
        &self,
        scene: Option<&ObservedScene>,
        input: Option<&ObservedInput>,
    ) -> Option<ObservedSceneItem> {
        let (scene, input) = (scene?, input?);
        let items = self.managed.items_by_scene.get(&scene.scene_uuid)?;
        let mut matches = items.iter().filter(|item| item.source_uuid == input.input_uuid);
        let first = matches.next()?;
        if matches.next().is_some() { None } else { Some(first.clone()) }
    }

    /// Removes what the snapshot no longer has: items of managed inputs no desired layer places,
    /// registry items of removed inputs, removed scenes, then removed inputs once nothing places
    /// them. Items an operator placed from outside the namespace are kept.
    fn prune(&mut self) {
        let source_ids: HashSet<&str> = self.sources.keys().copied().collect();
        let scene_ids: HashSet<&str> = self.input.desired.scenes.iter().map(|scene| scene.id.as_str()).collect();
        let mut removals = self.prune_items(&source_ids, &scene_ids);
        let scenes: Vec<(String, ObservedScene)> =
            self.managed.scenes.iter().map(|(id, scene)| (id.clone(), scene.clone())).collect();
        for (id, scene) in scenes {
            if scene_ids.contains(id.as_str()) {
                continue;
            }
            let key = format!("scene:remove:{id}");
            removals.push(key.clone());
            self.push(
                key,
                Phase::RemoveScenes,
                Vec::new(),
                true,
                OperationKind::RemoveScene { scene_uuid: scene.scene_uuid },
            );
        }
        let inputs: Vec<(String, String)> =
            self.managed.inputs.iter().map(|(id, input)| (id.clone(), input.input_uuid.clone())).collect();
        for (id, input_uuid) in inputs {
            if source_ids.contains(id.as_str()) {
                continue;
            }
            self.push(
                format!("input:remove:{id}"),
                Phase::RemoveInputs,
                removals.clone(),
                true,
                OperationKind::RemoveInput { input_uuid },
            );
        }
    }

    /// Removes stale items from the registry and from scenes that stay, and returns their keys.
    fn prune_items(&mut self, source_ids: &HashSet<&str>, scene_ids: &HashSet<&str>) -> Vec<String> {
        let removed_inputs: HashSet<String> = self
            .managed
            .inputs
            .iter()
            .filter(|(id, _)| !source_ids.contains(id.as_str()))
            .map(|(_, input)| input.input_uuid.clone())
            .collect();
        let registry_uuid = self.managed.registry.as_ref().map(|scene| scene.scene_uuid.clone());
        let kept_scenes: Vec<String> = registry_uuid
            .iter()
            .cloned()
            .chain(
                self.managed
                    .scenes
                    .iter()
                    .filter(|(id, _)| scene_ids.contains(id.as_str()))
                    .map(|(_, scene)| scene.scene_uuid.clone()),
            )
            .collect();
        let mut removals = Vec::new();
        for scene_uuid in kept_scenes {
            let is_registry = registry_uuid.as_deref() == Some(scene_uuid.as_str());
            let items = self.managed.items_by_scene.get(&scene_uuid).cloned().unwrap_or_default();
            for item in items {
                let stale = if is_registry {
                    removed_inputs.contains(&item.source_uuid)
                } else {
                    !self.matched.contains(&item_identity(&scene_uuid, item.scene_item_id))
                        && parse_managed_name(&item.source_name, self.show).is_some()
                };
                if !stale {
                    continue;
                }
                let key =
                    format!("placement:remove:{scene_uuid}:{}", crate::json::js_number_string(item.scene_item_id));
                removals.push(key.clone());
                self.push(
                    key,
                    Phase::RemovePlacements,
                    Vec::new(),
                    true,
                    OperationKind::RemovePlacement {
                        scene_uuid: scene_uuid.clone(),
                        scene_item_id: item.scene_item_id,
                    },
                );
            }
        }
        removals
    }
}

#[derive(Clone)]
struct DesiredFilter {
    filter_name: String,
    filter_kind: String,
    filter_settings: JsonObject,
}

enum FilterStep {
    Remove(String),
    Create(DesiredFilter),
    Settings(DesiredFilter),
    Index(String, f64),
}

/// Whether the managed filters are in the channel's order once missing ones are added after
/// every other filter: the kept ones in increasing observed position, none after a new one.
fn filters_ordered(desired: &[DesiredFilter], kept: &[(String, ObservedFilter)]) -> bool {
    let mut previous = f64::NEG_INFINITY;
    let mut created = false;
    for filter in desired {
        match kept.iter().find(|(name, _)| *name == filter.filter_name) {
            None => created = true,
            Some((_, existing)) => {
                if created || existing.filter_index <= previous {
                    return false;
                }
                previous = existing.filter_index;
            }
        }
    }
    true
}

/// The parts of `desired` that `current` does not already have.
fn audio_changes(desired: &DesiredAudio, current: &ObsAudioState) -> Vec<AudioChange> {
    let mut changes = Vec::new();
    if let Some(muted) = desired.muted
        && muted != current.muted
    {
        changes.push(AudioChange::Muted(muted));
    }
    if let Some(volume) = desired.volume_db
        && !near(volume, current.volume_db, VOLUME_TOLERANCE_DB)
    {
        changes.push(AudioChange::VolumeDb(volume));
    }
    if let Some(balance) = desired.balance
        && !near(balance, current.balance, BALANCE_TOLERANCE)
    {
        changes.push(AudioChange::Balance(balance));
    }
    if let Some(offset) = desired.sync_offset_ms
        && offset != current.sync_offset_ms
    {
        changes.push(AudioChange::SyncOffsetMs(offset));
    }
    if let Some(monitor) = &desired.monitor_type
        && *monitor != current.monitor_type
    {
        changes.push(AudioChange::MonitorType(monitor.clone()));
    }
    if let Some(tracks) = &desired.tracks
        && !contains(&current.tracks, tracks)
    {
        changes.push(AudioChange::Tracks(tracks.clone()));
    }
    changes
}

/// Whether two values are within `tolerance`; minus infinity is the quietest volume there is.
fn near(desired: f64, current: f64, tolerance: f64) -> bool {
    (desired.max(-100.0) - current.max(-100.0)).abs() <= tolerance
}

fn existing_item(item_id: &str, scene: &ObservedScene, observed: &ObservedSceneItem) -> PresentItem {
    PresentItem {
        item_id: item_id.to_owned(),
        placement: PlacementRef::Existing {
            scene_uuid: scene.scene_uuid.clone(),
            scene_item_id: observed.scene_item_id,
        },
        depends_on: Vec::new(),
        observed_index: Some(observed.scene_item_index),
    }
}

fn item_identity(scene_uuid: &str, scene_item_id: f64) -> String {
    format!("{scene_uuid}:{}", crate::json::js_number_string(scene_item_id))
}

/// Where a source with no picture sits: one pixel outside the canvas, so an input that would show
/// something shows nothing, while its item stays active and OBS mixes its audio.
fn pictureless_transform() -> JsonObject {
    transform_object(-2.0, -2.0, 0.0, "OBS_BOUNDS_STRETCH", 5, 1.0, 1.0, [0.0; 4])
}

#[allow(clippy::too_many_arguments)]
fn transform_object(
    x: f64,
    y: f64,
    rotation: f64,
    bounds_type: &str,
    bounds_alignment: u32,
    width: f64,
    height: f64,
    [top, right, bottom, left]: [f64; 4],
) -> JsonObject {
    let mut transform = JsonObject::new();
    transform.insert("positionX".into(), number(x));
    transform.insert("positionY".into(), number(y));
    transform.insert("rotation".into(), number(rotation));
    transform.insert("alignment".into(), 5.into());
    transform.insert("boundsType".into(), bounds_type.into());
    transform.insert("boundsAlignment".into(), bounds_alignment.into());
    transform.insert("boundsWidth".into(), number(width));
    transform.insert("boundsHeight".into(), number(height));
    transform.insert("cropTop".into(), number(top));
    transform.insert("cropRight".into(), number(right));
    transform.insert("cropBottom".into(), number(bottom));
    transform.insert("cropLeft".into(), number(left));
    transform
}

/// The item's OBS transform: OBS's own fit for a whole-source `cover` or `contain` it can fit by
/// itself, stretch bounds and source-pixel crop otherwise. Where OBS takes `cropToBounds`, every
/// transform but `cover` sets it off.
pub fn to_obs_transform(item: &Item, source_size: &Size, crop_to_bounds: bool) -> JsonObject {
    if let Some(native) = native_fit_transform(item, crop_to_bounds) {
        return native;
    }
    let mut transform = pixel_transform(item, source_size);
    if crop_to_bounds {
        transform.insert("cropToBounds".into(), false.into());
    }
    transform
}

/// Lets OBS fit the whole source into the frame: `cover` as scale-outer bounds cropped to the
/// bounds, `contain` as scale-inner bounds. `None`, for the pixel path, when the placement is not a
/// whole-source fit, the canvas clips the frame, `cover` has no `cropToBounds`, or `contain` is
/// rotated.
fn native_fit_transform(item: &Item, crop_to_bounds: bool) -> Option<JsonObject> {
    let ContentPlacement { fit, alignment, .. } = &item.placement;
    let fit = (*fit)?;
    if !matches!(fit, Fit::Cover | Fit::Contain) || item.clip.is_some() {
        return None;
    }
    let usable = if fit == Fit::Cover { crop_to_bounds } else { item.rotation == 0.0 };
    if !usable {
        return None;
    }
    let bounds = if fit == Fit::Cover { "OBS_BOUNDS_SCALE_OUTER" } else { "OBS_BOUNDS_SCALE_INNER" };
    let frame = &item.frame;
    let mut transform = transform_object(
        frame.x,
        frame.y,
        item.rotation,
        bounds,
        obs_alignment(alignment),
        frame.width,
        frame.height,
        [0.0; 4],
    );
    if crop_to_bounds {
        transform.insert("cropToBounds".into(), (fit == Fit::Cover).into());
    }
    Some(transform)
}

/// OBS alignment flags: center is 0, then left 1, right 2, top 4, bottom 8.
fn obs_alignment(alignment: &ContentAlignment) -> u32 {
    let horizontal = match alignment.horizontal {
        HorizontalAlignment::Left => 1,
        HorizontalAlignment::Center => 0,
        HorizontalAlignment::Right => 2,
    };
    let vertical = match alignment.vertical {
        VerticalAlignment::Top => 4,
        VerticalAlignment::Center => 0,
        VerticalAlignment::Bottom => 8,
    };
    horizontal | vertical
}

/// Whether the snapshot places a whole-source `cover` that only `cropToBounds` lets OBS fit.
pub fn needs_crop_to_bounds(snapshot: &Snapshot) -> bool {
    snapshot
        .scenes
        .iter()
        .flat_map(|scene| &scene.items)
        .any(|item| item.placement.fit == Some(Fit::Cover) && item.clip.is_none())
}

/// Converts placement and clipping into stretch bounds and source-pixel crop. A clip shrinks the
/// bounds and adds the cut part to the crop, in pixels of the declared source size.
fn pixel_transform(item: &Item, source_size: &Size) -> JsonObject {
    let ContentPlacement { destination, source_crop, .. } = &item.placement;
    let Insets { top, right, bottom, left } = *source_crop;
    let visible =
        item.clip.as_ref().and_then(|clip| intersect(destination, clip)).unwrap_or_else(|| destination.clone());
    let scale_x = destination.width / (source_size.width - left - right);
    let scale_y = destination.height / (source_size.height - top - bottom);
    transform_object(
        visible.x,
        visible.y,
        item.rotation,
        "OBS_BOUNDS_STRETCH",
        5,
        visible.width,
        visible.height,
        [
            round(top + (visible.y - destination.y) / scale_y),
            round(right + (destination.x + destination.width - visible.x - visible.width) / scale_x),
            round(bottom + (destination.y + destination.height - visible.y - visible.height) / scale_y),
            round(left + (visible.x - destination.x) / scale_x),
        ],
    )
}

/// The intersection of two rectangles, or `None` when they do not overlap.
fn intersect(first: &Rect, second: &Rect) -> Option<Rect> {
    let x = first.x.max(second.x);
    let y = first.y.max(second.y);
    let right = (first.x + first.width).min(second.x + second.width);
    let bottom = (first.y + first.height).min(second.y + second.height);
    if right <= x || bottom <= y {
        return None;
    }
    Some(Rect { x, y, width: right - x, height: bottom - y })
}

/// Rounds to four decimals, as JavaScript's `Math.round(value * 10000) / 10000` does.
fn round(value: f64) -> f64 {
    (value * 10_000.0 + 0.5).floor() / 10_000.0
}
