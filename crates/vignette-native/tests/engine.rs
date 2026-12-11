//! The native runtime (the kernel and its medium) under random streams and random plugin timing: sources created, updated,
//! recreated, failing, removed and changing kind; scene switches; events; new setups; all arriving
//! with random gaps, so updates coalesce and plugin work overlaps differently each case. After the
//! stream settles, and after shutdown, the handles' histories must be consistent.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use proptest::prelude::*;
use serde_json::{Value, json};
use vignette_native::{Gpu, NativeRuntime, PluginError, SourceContext, SourceHandle, SourcePlugin, Updated};
use vignette_target::BoxFuture;
use vignette_target::status::{SourceStatus, TargetStatus};
use vignette_target::stream::{MessageStream, ShowEvent, Source, StreamMessage};

/// What happened to handles, in order.
#[derive(Debug, Clone, PartialEq)]
enum Op {
    Created { handle: u64, source: String },
    Updated { handle: u64 },
    Shown { handle: u64, shown: bool },
    Event { handle: u64, number: u64 },
    Disposed { handle: u64 },
}

#[derive(Default)]
struct Log {
    ops: Vec<Op>,
    next: u64,
}

#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct FakeProps {
    delay_ms: u64,
    fail: bool,
    recreate: bool,
}

struct FakePlugin {
    kind: &'static str,
    log: Arc<Mutex<Log>>,
}

struct FakeHandle {
    handle: u64,
    log: Arc<Mutex<Log>>,
}

fn fake_props(source: &Source) -> FakeProps {
    serde_json::from_value(Value::Object(source.props.clone().into_iter().collect())).unwrap_or_default()
}

impl SourcePlugin for FakePlugin {
    fn kind(&self) -> &str {
        self.kind
    }

    fn create(
        &self,
        source: Source,
        _context: SourceContext,
    ) -> BoxFuture<'_, Result<Box<dyn SourceHandle>, PluginError>> {
        let log = Arc::clone(&self.log);
        Box::pin(async move {
            let props = fake_props(&source);
            tokio::time::sleep(Duration::from_millis(props.delay_ms)).await;
            if props.fail {
                return Err(PluginError::new("asked to fail"));
            }
            let mut locked = log.lock().expect("log");
            locked.next += 1;
            let handle = locked.next;
            locked.ops.push(Op::Created { handle, source: source.id.clone() });
            drop(locked);
            Ok(Box::new(FakeHandle { handle, log }) as Box<dyn SourceHandle>)
        })
    }
}

impl SourceHandle for FakeHandle {
    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async move {
            let props = fake_props(&source);
            tokio::time::sleep(Duration::from_millis(props.delay_ms)).await;
            self.log.lock().expect("log").ops.push(Op::Updated { handle: self.handle });
            if props.fail {
                Err(PluginError::new("asked to fail"))
            } else if props.recreate {
                Ok(Updated::Recreate)
            } else {
                Ok(Updated::Applied)
            }
        })
    }

    fn event(&mut self, event: &ShowEvent) {
        let number = event.extra.get("number").and_then(Value::as_u64).unwrap_or_default();
        self.log.lock().expect("log").ops.push(Op::Event { handle: self.handle, number });
    }

    fn shown(&mut self, shown: bool) {
        self.log.lock().expect("log").ops.push(Op::Shown { handle: self.handle, shown });
    }

    fn dispose(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            tokio::task::yield_now().await;
            self.log.lock().expect("log").ops.push(Op::Disposed { handle: self.handle });
        })
    }
}

/// One source in one update.
#[derive(Debug, Clone)]
struct SourceSpec {
    id: usize,
    other_kind: bool,
    version: u8,
    delay_ms: u64,
    fail: bool,
    recreate: bool,
    /// Placed in scene `a`, `b`, both or neither; visible or not.
    scenes: (bool, bool),
    visible: bool,
}

#[derive(Debug, Clone)]
enum Step {
    Update {
        sources: Vec<SourceSpec>,
        scene_b: bool,
    },
    /// An event aimed at one source, or at every source.
    Event {
        target: Option<usize>,
    },
    /// The same show's setup again, or another show's.
    Setup {
        new_show: bool,
    },
}

const POOL: usize = 5;

fn source_spec() -> impl Strategy<Value = SourceSpec> {
    (
        0..POOL,
        prop::bool::weighted(0.15),
        0u8..3,
        prop_oneof![3 => Just(0u64), 2 => 0u64..25],
        prop::bool::weighted(0.12),
        prop::bool::weighted(0.12),
        (any::<bool>(), any::<bool>()),
        prop::bool::weighted(0.8),
    )
        .prop_map(|(id, other_kind, version, delay_ms, fail, recreate, scenes, visible)| SourceSpec {
            id,
            other_kind,
            version,
            delay_ms,
            fail,
            recreate,
            scenes,
            visible,
        })
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        6 => (prop::collection::vec(source_spec(), 0..POOL), any::<bool>()).prop_map(|(mut sources, scene_b)| {
            // One spec per source id.
            let mut seen = HashSet::new();
            sources.retain(|source| seen.insert(source.id));
            Step::Update { sources, scene_b }
        }),
        3 => prop::option::of(0..POOL).prop_map(|target| Step::Event { target }),
        1 => prop::bool::weighted(0.3).prop_map(|new_show| Step::Setup { new_show }),
    ]
}

fn canvas() -> Value {
    json!({ "width": 64, "height": 36, "frameRate": 30 })
}

fn setup(show: &str) -> Value {
    json!({ "kind": "setup", "id": show, "canvas": canvas(), "assets": { "version": "v", "entries": [] }, "serve": {} })
}

fn source_id(id: usize) -> String {
    format!("s{id}")
}

fn snapshot(show: &str, revision: i64, sources: &[SourceSpec], scene_b: bool) -> Value {
    let rect = json!({ "x": 0, "y": 0, "width": 16, "height": 16 });
    let item = |source: &SourceSpec| {
        json!({
            "id": format!("item-{}", source.id),
            "sourceId": source_id(source.id),
            "frame": rect,
            "placement": {
                "destination": rect,
                "sourceCrop": { "top": 0, "right": 0, "bottom": 0, "left": 0 },
                "alignment": { "horizontal": "center", "vertical": "center" },
                "fit": "stretch",
            },
            "visible": source.visible,
            "opacity": 1,
            "rotation": 0,
        })
    };
    let scene = |id: &str, pick: fn(&SourceSpec) -> bool| json!({ "id": id, "items": sources.iter().filter(|source| pick(source)).map(item).collect::<Vec<_>>(), "audio": [] });
    json!({
        "kind": "update",
        "snapshot": {
            "id": show,
            "revision": revision,
            "canvas": canvas(),
            "activeScene": if scene_b { "b" } else { "a" },
            "scenes": [scene("a", |source| source.scenes.0), scene("b", |source| source.scenes.1)],
            "sources": sources.iter().map(|source| json!({
                "id": source_id(source.id),
                "kind": if source.other_kind { "fake-other" } else { "fake" },
                "props": { "version": source.version, "delayMs": source.delay_ms, "fail": source.fail, "recreate": source.recreate },
                "size": { "width": 16, "height": 16 },
            })).collect::<Vec<_>>(),
            "mix": null,
        }
    })
}

fn gpu() -> Gpu {
    static GPU: OnceLock<Gpu> = OnceLock::new();
    GPU.get_or_init(|| Gpu::new().expect("a GPU for engine tests")).clone()
}

/// What the test expects of the final state, from the steps it sent.
struct Expected {
    revision: i64,
    sources: Vec<SourceSpec>,
    scene_b: bool,
    /// Events that must reach their source's handle: aimed at a source that, from the update before
    /// the event to the end, is always present, of one kind, and never asked to fail.
    must_arrive: Vec<(u64, String)>,
}

/// Sends the steps with the given gaps and returns what the end state must be.
async fn send(
    steps: &[Step],
    gaps: &[u64],
    sender: tokio::sync::mpsc::Sender<Result<StreamMessage, vignette_target::stream::StreamError>>,
) -> Option<Expected> {
    let message = |value: Value| Ok(serde_json::from_value::<StreamMessage>(value).expect("a stream message"));
    let mut show = "show".to_owned();
    let mut revision = 0;
    let mut current: Option<(Vec<SourceSpec>, bool)> = None;
    // Per event: its number, target, and the updates after it.
    let mut events: Vec<(u64, usize, usize)> = Vec::new();
    let mut updates: Vec<Vec<SourceSpec>> = Vec::new();
    let mut setups_after: Vec<usize> = Vec::new();
    sender.send(message(setup(&show))).await.ok()?;
    for (index, step) in steps.iter().enumerate() {
        if let Some(gap) = gaps.get(index).copied().filter(|gap| *gap > 0) {
            tokio::time::sleep(Duration::from_millis(gap)).await;
        }
        match step {
            Step::Update { sources, scene_b } => {
                revision += 1;
                sender.send(message(snapshot(&show, revision, sources, *scene_b))).await.ok()?;
                updates.push(sources.clone());
                current = Some((sources.clone(), *scene_b));
            }
            Step::Event { target } => {
                let number = index as u64 + 1;
                let mut event = json!({ "kind": "media:restart", "number": number });
                if let Some(target) = target {
                    event["sourceId"] = json!(source_id(*target));
                    if current.is_some() {
                        events.push((number, *target, updates.len()));
                    }
                }
                sender.send(message(json!({ "kind": "event", "event": event }))).await.ok()?;
            }
            Step::Setup { new_show } => {
                if *new_show {
                    show = format!("show-{index}");
                    // A new show starts without sources until its first update.
                    current = None;
                }
                sender.send(message(setup(&show))).await.ok()?;
                setups_after.push(updates.len());
                // The same show's setup is a reconnect, which replays the latest update.
                if let (false, Some((sources, scene_b))) = (*new_show, &current) {
                    sender.send(message(snapshot(&show, revision, sources, *scene_b))).await.ok()?;
                }
            }
        }
    }
    let (sources, scene_b) = current?;
    // An event must arrive when its source is present and healthy in the update before it and in
    // every update after, with no setup in between.
    let must_arrive = events
        .into_iter()
        .filter(|(_, target, after)| {
            let steady = updates[after - 1..]
                .iter()
                .all(|update| update.iter().any(|source| source.id == *target && !source.fail && !source.other_kind));
            steady && !setups_after.iter().any(|setup| setup >= after)
        })
        .map(|(number, target, _)| (number, source_id(target)))
        .collect();
    Some(Expected { revision, sources, scene_b, must_arrive })
}

async fn settled(status: &mut tokio::sync::watch::Receiver<TargetStatus>, revision: i64) -> TargetStatus {
    let wait = status.wait_for(|status| {
        status.revision.settled == Some(revision)
            && status.revision.desired == Some(revision)
            && status.phase == vignette_target::status::Phase::Settled
            && status.sources.values().all(|source| *source != SourceStatus::Preparing)
    });
    let result =
        tokio::time::timeout(Duration::from_secs(5), wait).await.map(|settled| settled.map(|status| status.clone()));
    match result {
        Ok(settled) => settled.expect("status"),
        Err(_) => panic!("the stream did not settle at revision {revision}: {:?}", *status.borrow()),
    }
}

/// Each handle's source, where in the log it was disposed, and what it was last told of being shown.
struct Lifetimes {
    sources: HashMap<u64, String>,
    disposed: HashMap<u64, usize>,
    last_shown: HashMap<u64, bool>,
}

/// Every handle used only before its one disposal, and every handle disposed.
fn check_lifetimes(log: &[Op]) -> Result<Lifetimes, TestCaseError> {
    // Each handle: its source, and whether (and where) it was disposed.
    let mut sources: HashMap<u64, String> = HashMap::new();
    let mut disposed: HashMap<u64, usize> = HashMap::new();
    let mut last_shown: HashMap<u64, bool> = HashMap::new();
    for (index, op) in log.iter().enumerate() {
        match op {
            Op::Created { handle, source } => {
                sources.insert(*handle, source.clone());
            }
            Op::Disposed { handle } => {
                prop_assert!(disposed.insert(*handle, index).is_none(), "handle {handle} disposed twice");
            }
            Op::Updated { handle } | Op::Event { handle, .. } | Op::Shown { handle, .. } => {
                prop_assert!(!disposed.contains_key(handle), "{op:?} after handle {handle} was disposed");
                if let Op::Shown { shown, .. } = op {
                    last_shown.insert(*handle, *shown);
                }
            }
        }
    }
    // Everything is disposed after shutdown.
    for handle in sources.keys() {
        prop_assert!(disposed.contains_key(handle), "handle {handle} ({}) never disposed", sources[handle]);
    }
    Ok(Lifetimes { sources, disposed, last_shown })
}

fn check(log: &[Op], before_shutdown: usize, expected: &Expected, status: &TargetStatus) -> Result<(), TestCaseError> {
    let Lifetimes { sources, disposed, last_shown } = check_lifetimes(log)?;

    // At the settled end: one live handle per source that should have one, none for others.
    let live: Vec<(u64, &String)> = sources
        .iter()
        .filter(|(handle, _)| disposed.get(handle).is_none_or(|at| *at >= before_shutdown))
        .map(|(handle, source)| (*handle, source))
        .collect();
    let mut per_source: HashMap<&String, Vec<u64>> = HashMap::new();
    for (handle, source) in &live {
        per_source.entry(source).or_default().push(*handle);
    }
    for (source, handles) in &per_source {
        prop_assert!(handles.len() == 1, "{source} has live handles {handles:?}");
    }
    let final_ids: HashSet<String> = expected.sources.iter().map(|source| source_id(source.id)).collect();
    for source in per_source.keys() {
        prop_assert!(final_ids.contains(*source), "{source} has a live handle but is gone");
    }

    // The status describes the final snapshot.
    prop_assert_eq!(status.revision.settled, Some(expected.revision));
    let status_ids: HashSet<String> = status.sources.keys().cloned().collect();
    prop_assert_eq!(&status_ids, &final_ids);
    for source in &expected.sources {
        let id = source_id(source.id);
        let state = status.sources.get(&id);
        if source.fail {
            prop_assert_eq!(state, Some(&SourceStatus::Error), "{} should have failed", id);
        } else {
            prop_assert_eq!(
                state,
                Some(&SourceStatus::Live),
                "{} should be live: {:?}",
                id,
                status.source_errors.get(&id)
            );
            prop_assert!(per_source.contains_key(&id), "{id} is live without a handle");
        }
    }

    // Each live handle was last told whether the active scene shows it.
    for (handle, source) in &live {
        let spec = expected.sources.iter().find(|spec| &source_id(spec.id) == *source).expect("a final source");
        let placed = if expected.scene_b { spec.scenes.1 } else { spec.scenes.0 };
        let shown = placed && spec.visible;
        prop_assert_eq!(last_shown.get(handle).copied(), Some(shown), "handle {} of {}", handle, source);
    }

    // Events reach the sources they are aimed at.
    for (number, source) in &expected.must_arrive {
        let arrived =
            log[..before_shutdown].iter().filter(|op| matches!(op, Op::Event { number: n, .. } if n == number)).count();
        prop_assert_eq!(arrived, 1, "event {} for {} arrived {} times", number, source, arrived);
    }
    Ok(())
}

/// 64 cases, or `PROPTEST_CASES` for a longer soak.
fn cases() -> u32 {
    std::env::var("PROPTEST_CASES").ok().and_then(|cases| cases.parse().ok()).unwrap_or(64)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(), ..ProptestConfig::default() })]

    #[test]
    fn the_engine_keeps_handles_consistent(
        steps in prop::collection::vec(step(), 1..24),
        gaps in prop::collection::vec(prop_oneof![3 => Just(0u64), 1 => 0u64..15], 0..24),
        abrupt in prop::bool::weighted(0.25),
    ) {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().expect("a runtime");
        runtime.block_on(async {
            let log = Arc::new(Mutex::new(Log::default()));
            let dir = std::env::temp_dir().join(format!("vignette-engine-test-{}", std::process::id()));
            let native = NativeRuntime::builder()
                .without_builtins()
                .gpu(gpu())
                .dir(&dir)
                .plugin(FakePlugin { kind: "fake", log: Arc::clone(&log) })
                .plugin(FakePlugin { kind: "fake-other", log: Arc::clone(&log) })
                .build()
                .expect("a runtime");
            let mut status = native.watch_status();
            let (sender, receiver) = tokio::sync::mpsc::channel(64);
            native.follow(MessageStream::from_receiver(receiver));
            let expected = send(&steps, &gaps, sender.clone()).await;
            // Shut down mid-stream, with plugin work in flight: only lifetimes can be checked.
            let Some(expected) = expected.filter(|_| !abrupt) else {
                native.shutdown().await;
                tokio::time::sleep(Duration::from_millis(50)).await;
                let ops = log.lock().expect("log").ops.clone();
                check_lifetimes(&ops)?;
                return Ok(());
            };
            let status = settled(&mut status, expected.revision).await;
            // Let disposals the engine spawned finish.
            tokio::time::sleep(Duration::from_millis(50)).await;
            let before_shutdown = log.lock().expect("log").ops.len();
            native.shutdown().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            let ops = log.lock().expect("log").ops.clone();
            check(&ops, before_shutdown, &expected, &status)
        })?;
    }
}
