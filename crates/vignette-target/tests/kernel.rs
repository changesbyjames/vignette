//! The kernel under random streams and random plugin timing: sources created, updated,
//! recreated, failing, removed and changing kind; scene switches; events; new setups; all arriving
//! with random gaps, so updates coalesce and source work overlaps differently each case; and
//! shutdowns mid-stream. After the stream settles, and after shutdown, the handles' histories must
//! be consistent: each used only while it lives and disposed once, one live handle per source,
//! the status as the last snapshot says, `shown` as its active scene says, every event delivered
//! to the source it is for. A fake medium renders, with random delays.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use proptest::prelude::*;
use serde_json::{Value, json};
use vignette_target::BoxFuture;
use vignette_target::assets::AssetStore;
use vignette_target::kernel::{Kernel, KernelHandle, KernelOptions, Medium, Updated};
use vignette_target::status::{SourceStatus, TargetStatus};
use vignette_target::stream::{MessageStream, SetupMessage, ShowEvent, Snapshot, Source, StreamMessage};

/// What happened to handles, in order.
#[derive(Debug, Clone, PartialEq)]
enum Op {
    Created { handle: u64, source: String },
    Updated { handle: u64 },
    Shown { handle: u64, shown: bool },
    Event { handle: u64, number: u64 },
    Disposed { handle: u64 },
    Rendered { revision: i64, live: Vec<u64> },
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

/// Renders nothing, after a short random wait; knows the kinds `fake` and `fake-other`.
struct FakeMedium {
    log: Arc<Mutex<Log>>,
}

struct FakeHandle {
    handle: u64,
    log: Arc<Mutex<Log>>,
}

fn fake_props(source: &Source) -> FakeProps {
    serde_json::from_value(Value::Object(source.props.clone().into_iter().collect())).unwrap_or_default()
}

impl Medium for FakeMedium {
    type Handle = FakeHandle;
    type Presentation = u64;

    fn setup(&self, _setup: &SetupMessage, _replay: bool) {}

    fn create(&self, source: Source) -> BoxFuture<'static, Result<FakeHandle, String>> {
        let log = Arc::clone(&self.log);
        Box::pin(async move {
            if !matches!(source.kind.as_str(), "fake" | "fake-other") {
                return Err(format!("no plugin for {}", source.kind.as_str()));
            }
            let props = fake_props(&source);
            tokio::time::sleep(Duration::from_millis(props.delay_ms)).await;
            if props.fail {
                return Err("asked to fail".into());
            }
            let mut locked = log.lock().expect("log");
            locked.next += 1;
            let handle = locked.next;
            locked.ops.push(Op::Created { handle, source: source.id.clone() });
            drop(locked);
            Ok(FakeHandle { handle, log })
        })
    }

    fn present(&self, handle: &FakeHandle) -> u64 {
        handle.handle
    }

    fn render(&self, snapshot: Arc<Snapshot>, live: HashMap<String, u64>) -> BoxFuture<'static, Result<(), String>> {
        let log = Arc::clone(&self.log);
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(snapshot.revision.unsigned_abs() % 3)).await;
            let mut live: Vec<u64> = live.into_values().collect();
            live.sort_unstable();
            log.lock().expect("log").ops.push(Op::Rendered { revision: snapshot.revision, live });
            Ok(())
        })
    }
}

impl KernelHandle for FakeHandle {
    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, String>> {
        Box::pin(async move {
            let props = fake_props(&source);
            tokio::time::sleep(Duration::from_millis(props.delay_ms)).await;
            self.log.lock().expect("log").ops.push(Op::Updated { handle: self.handle });
            if props.fail {
                Err("asked to fail".into())
            } else if props.recreate {
                Ok(Updated::Recreate)
            } else {
                Ok(Updated::Applied)
            }
        })
    }

    fn event(&mut self, event: ShowEvent) -> BoxFuture<'_, ()> {
        let number = event.extra.get("number").and_then(Value::as_u64).unwrap_or_default();
        self.log.lock().expect("log").ops.push(Op::Event { handle: self.handle, number });
        Box::pin(async {})
    }

    fn shown(&mut self, shown: bool) {
        self.log.lock().expect("log").ops.push(Op::Shown { handle: self.handle, shown });
    }

    fn dispose(self) -> BoxFuture<'static, ()> {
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

/// The final revision settled with every source created or failed: a revision settles with the
/// sources live when it renders, and again as later creates finish.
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
            Op::Rendered { .. } => {}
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
    fn the_kernel_keeps_handles_consistent(
        steps in prop::collection::vec(step(), 1..24),
        gaps in prop::collection::vec(prop_oneof![3 => Just(0u64), 1 => 0u64..15], 0..24),
        abrupt in prop::bool::weighted(0.25),
    ) {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().expect("a runtime");
        runtime.block_on(async {
            let log = Arc::new(Mutex::new(Log::default()));
            let dir = std::env::temp_dir().join(format!("vignette-kernel-test-{}", std::process::id()));
            let kernel = Kernel::start(
                Arc::new(FakeMedium { log: Arc::clone(&log) }),
                KernelOptions { assets: Arc::new(AssetStore::new(dir)), fetch: None, kinds: None },
            );
            let mut status = kernel.status();
            let (sender, receiver) = tokio::sync::mpsc::channel(64);
            kernel.follow(MessageStream::from_receiver(receiver));
            let expected = send(&steps, &gaps, sender.clone()).await;
            // Shut down mid-stream, with source work in flight: only lifetimes can be checked.
            let Some(expected) = expected.filter(|_| !abrupt) else {
                tokio::time::timeout(Duration::from_secs(10), kernel.dispose()).await.expect("disposal ends");
                let ops = log.lock().expect("log").ops.clone();
                check_lifetimes(&ops)?;
                return Ok(());
            };
            let status = settled(&mut status, expected.revision).await;
            // Let removed sources' tasks finish disposing.
            tokio::time::sleep(Duration::from_millis(50)).await;
            let before_shutdown = log.lock().expect("log").ops.len();
            tokio::time::timeout(Duration::from_secs(10), kernel.dispose()).await.expect("disposal ends");
            let ops = log.lock().expect("log").ops.clone();
            check(&ops, before_shutdown, &expected, &status)
        })?;
    }
}

/// `<Pending>` boundaries, resolved by the kernel: a medium whose handles report being drawn when
/// the test says, and that keeps every snapshot it renders.
mod pending {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::{Value, json};
    use tokio::sync::watch;
    use vignette_target::BoxFuture;
    use vignette_target::assets::AssetStore;
    use vignette_target::kernel::{Kernel, KernelHandle, KernelOptions, Medium, Updated};
    use vignette_target::status::TargetStatus;
    use vignette_target::stream::{SetupMessage, ShowEvent, Snapshot, Source, StreamMessage, decode_message_value};

    #[derive(Default)]
    struct Shared {
        /// Each source's "drawn" signal, set by the test.
        drawn: HashMap<String, watch::Sender<bool>>,
        rendered: Vec<Arc<Snapshot>>,
        /// Disposed sources, each with how many renders came before its disposal.
        disposed: Vec<(String, usize)>,
    }

    struct DrawnMedium {
        shared: Arc<Mutex<Shared>>,
    }

    struct DrawnHandle {
        id: String,
        shared: Arc<Mutex<Shared>>,
    }

    impl Medium for DrawnMedium {
        type Handle = DrawnHandle;
        type Presentation = ();

        fn setup(&self, _setup: &SetupMessage, _replay: bool) {}

        fn create(&self, source: Source) -> BoxFuture<'static, Result<DrawnHandle, String>> {
            let shared = Arc::clone(&self.shared);
            Box::pin(async move { Ok(DrawnHandle { id: source.id, shared }) })
        }

        fn present(&self, _handle: &DrawnHandle) {}

        fn render(
            &self,
            snapshot: Arc<Snapshot>,
            _live: HashMap<String, ()>,
        ) -> BoxFuture<'static, Result<(), String>> {
            self.shared.lock().expect("shared").rendered.push(snapshot);
            Box::pin(async { Ok(()) })
        }
    }

    impl KernelHandle for DrawnHandle {
        fn update(&mut self, _source: Source) -> BoxFuture<'_, Result<Updated, String>> {
            Box::pin(async { Ok(Updated::Applied) })
        }

        fn event(&mut self, _event: ShowEvent) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }

        /// Sources named `slow-*` report being drawn when the test says; others are ready when live.
        fn ready(&mut self) -> Option<watch::Receiver<bool>> {
            if !self.id.starts_with("slow") {
                return None;
            }
            let mut shared = self.shared.lock().expect("shared");
            Some(shared.drawn.entry(self.id.clone()).or_insert_with(|| watch::channel(false).0).subscribe())
        }

        fn dispose(self) -> BoxFuture<'static, ()> {
            let mut shared = self.shared.lock().expect("shared");
            let renders = shared.rendered.len();
            shared.disposed.push((self.id, renders));
            Box::pin(async {})
        }
    }

    fn message(value: Value) -> StreamMessage {
        decode_message_value(value).expect("a valid stream message")
    }

    fn item(id: &str, source: &str) -> Value {
        let rect = json!({ "x": 0, "y": 0, "width": 16, "height": 16 });
        json!({
            "id": id,
            "sourceId": source,
            "frame": rect,
            "placement": {
                "destination": rect,
                "sourceCrop": { "top": 0, "right": 0, "bottom": 0, "left": 0 },
                "alignment": { "horizontal": "center", "vertical": "center" },
                "fit": "stretch",
            },
            "visible": true,
            "opacity": 1,
            "rotation": 0,
        })
    }

    /// One scene: `content` placed by item `main` inside a boundary, over a fallback `spinner`.
    fn update(revision: i64, content: &str, hold: &str) -> StreamMessage {
        update_with(revision, content, Some(hold))
    }

    /// One scene placing `content` by item `main`, inside a boundary when `hold` is given.
    fn update_with(revision: i64, content: &str, hold: Option<&str>) -> StreamMessage {
        let pending = hold.map_or_else(Vec::new, |hold| {
            vec![json!({
                "id": "p",
                "content": ["main"],
                "at": 1,
                "fallback": [item("loading", "spinner")],
                "hold": hold,
            })]
        });
        let source = |id: &str| json!({ "id": id, "kind": "fake", "props": {}, "size": { "width": 16, "height": 16 } });
        message(json!({
            "kind": "update",
            "snapshot": {
                "id": "show",
                "revision": revision,
                "canvas": { "width": 64, "height": 36, "frameRate": 30 },
                "activeScene": "a",
                "scenes": [{
                    "id": "a",
                    "items": [item("main", content)],
                    "pending": pending,
                }],
                "sources": [source(content), source("spinner")],
            },
        }))
    }

    fn start() -> (Kernel<DrawnMedium>, Arc<Mutex<Shared>>) {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let dir = std::env::temp_dir().join(format!("vignette-pending-test-{}", std::process::id()));
        let kernel = Kernel::start(
            Arc::new(DrawnMedium { shared: Arc::clone(&shared) }),
            KernelOptions { assets: Arc::new(AssetStore::new(dir)), fetch: None, kinds: None },
        );
        kernel.apply(message(json!({
            "kind": "setup",
            "id": "show",
            "canvas": { "width": 64, "height": 36, "frameRate": 30 },
            "assets": { "version": "v", "entries": [] },
            "serve": {},
        })));
        (kernel, shared)
    }

    /// The items of the last render, as `(item, source, visible)`.
    async fn shows(shared: &Arc<Mutex<Shared>>, wanted: &[(&str, &str, bool)]) {
        let wanted: Vec<(String, String, bool)> =
            wanted.iter().map(|(item, source, visible)| ((*item).to_owned(), (*source).to_owned(), *visible)).collect();
        let last = || {
            let shared = shared.lock().expect("shared");
            shared.rendered.last().map(|snapshot| {
                snapshot.scenes[0]
                    .items
                    .iter()
                    .map(|item| (item.id.clone(), item.source_id.clone(), item.visible))
                    .collect::<Vec<_>>()
            })
        };
        for _ in 0..200 {
            if last().as_ref() == Some(&wanted) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the last render shows {:?}, not {wanted:?}", last());
    }

    fn draw(shared: &Arc<Mutex<Shared>>, id: &str) {
        let mut shared = shared.lock().expect("shared");
        shared.drawn.entry(id.to_owned()).or_insert_with(|| watch::channel(false).0).send_replace(true);
    }

    async fn status(kernel: &Kernel<DrawnMedium>, check: impl Fn(&TargetStatus) -> bool) {
        let mut status = kernel.status();
        tokio::time::timeout(Duration::from_secs(1), status.wait_for(check))
            .await
            .expect("the status")
            .expect("a status");
    }

    #[tokio::test]
    async fn the_fallback_shows_until_the_content_is_drawn() {
        let (kernel, shared) = start();
        kernel.apply(update(1, "slow-a", "none"));
        shows(&shared, &[("main", "slow-a", true), ("loading", "spinner", true)]).await;
        status(&kernel, |status| status.ready.get("slow-a") == Some(&false)).await;
        draw(&shared, "slow-a");
        shows(&shared, &[("main", "slow-a", true), ("loading", "spinner", false)]).await;
        status(&kernel, |status| status.ready.get("slow-a") == Some(&true)).await;
        kernel.dispose().await;
    }

    #[tokio::test]
    async fn a_source_already_drawn_never_flashes_the_fallback() {
        let (kernel, shared) = start();
        kernel.apply(update_with(1, "slow-a", None));
        shows(&shared, &[("main", "slow-a", true)]).await;
        draw(&shared, "slow-a");
        let before = shared.lock().expect("shared").rendered.len();
        // A boundary starts waiting on a source that has drawn: its watcher's first report is
        // awaited before anything is presented.
        kernel.apply(update(2, "slow-a", "none"));
        shows(&shared, &[("main", "slow-a", true), ("loading", "spinner", false)]).await;
        let flashed = shared.lock().expect("shared").rendered[before..]
            .iter()
            .any(|snapshot| snapshot.scenes[0].items.iter().any(|item| item.source_id == "spinner" && item.visible));
        assert!(!flashed, "no render showed the fallback");
        kernel.dispose().await;
    }

    #[tokio::test]
    async fn hold_previous_keeps_the_old_content_until_the_new_is_drawn() {
        let (kernel, shared) = start();
        kernel.apply(update(1, "quick", "previous"));
        shows(&shared, &[("main", "quick", true), ("loading", "spinner", false)]).await;
        kernel.apply(update(2, "slow-b", "previous"));
        // The new content draws beneath the old, which is kept with its handle.
        shows(&shared, &[("main", "slow-b", true), ("main~held", "quick", true), ("loading", "spinner", true)]).await;
        assert!(shared.lock().expect("shared").disposed.is_empty(), "the held source keeps its handle");
        draw(&shared, "slow-b");
        shows(&shared, &[("main", "slow-b", true), ("loading", "spinner", false)]).await;
        // The old source is disposed only after a render without it.
        for _ in 0..200 {
            if !shared.lock().expect("shared").disposed.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let (id, without) = {
            let shared = shared.lock().expect("shared");
            let (id, renders) = shared.disposed.first().cloned().expect("the old source is disposed");
            let without = shared.rendered[..renders]
                .iter()
                .any(|snapshot| snapshot.scenes[0].items.iter().all(|item| item.source_id != "quick"));
            (id, without)
        };
        assert_eq!(id, "quick");
        assert!(without, "disposed after a render without it");
        kernel.dispose().await;
    }
}
