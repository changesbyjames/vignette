//! The conformance harness's `probe` source kind as a Rust plugin: a port of
//! `packages/obs-conformance/src/plugins/probe-obs.ts`, trace for trace. It uses every member of
//! the plugin contract and leaves a trace of each in OBS: `load` and `create` counts, the input
//! kind chosen from `input_kinds`, the canvas, a resolved asset, a frame URL and whether `port`
//! gave a port in its settings' `vignette_probe`; a page written through `source_file`; and
//! `update`, `dispose` and `event` as vendor requests through `request`.
//!
//! It is also the reference for a plugin written in Rust and linked into the runtime.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use serde_json::json;
use vignette_obs::json::{JsonObject, js_number_string, number};
use vignette_obs::stream::{ShowEvent, Source};
use vignette_obs::{
    BoxFuture, ObsHandle, ObsInput, ObsSourcePlugin, PluginContext, PluginError, Updated, plugin::props,
};

/// The vendor name of the requests that mark a probe's lifetime.
const VENDOR: &str = "vignette-conformance";

/// Loads in this process.
static LOADS: AtomicU64 = AtomicU64::new(0);
/// Creates per source ID in this process.
static GENERATIONS: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());

/// The `probe` kind's plugin.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProbePlugin;

#[derive(Deserialize, Clone)]
struct ProbeProps {
    label: String,
    page: bool,
    asset: Option<String>,
    frame: Option<String>,
    recreate: bool,
    fail: String,
}

impl ObsSourcePlugin for ProbePlugin {
    fn kind(&self) -> &str {
        "probe"
    }

    fn load(&self) -> BoxFuture<'_, Result<(), PluginError>> {
        Box::pin(async {
            LOADS.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })
    }

    fn create(&self, source: Source, context: PluginContext) -> BoxFuture<'_, Result<Box<dyn ObsHandle>, PluginError>> {
        Box::pin(async move {
            let probe: ProbeProps = props(&source)?;
            if probe.fail == "create" {
                return Err(PluginError::new("The probe failed to create, on purpose."));
            }
            let generation = {
                let mut generations = GENERATIONS.lock().expect("generations");
                match generations.iter_mut().find(|(id, _)| *id == source.id) {
                    Some((_, count)) => {
                        *count += 1;
                        *count
                    }
                    None => {
                        generations.push((source.id.clone(), 1));
                        1
                    }
                }
            };
            let port = context.port().await?;
            let file = if probe.page { Some(context.source_file(&source.id, ".html").await?) } else { None };
            let mut state = ProbeState {
                probe,
                source,
                context,
                generation,
                port_assigned: port > 0,
                file,
                updates: 0,
                asset: None,
            };
            state.render().await?;
            if state.probe.recreate {
                Ok(Box::new(RecreatingProbe(state)) as Box<dyn ObsHandle>)
            } else {
                Ok(Box::new(state) as Box<dyn ObsHandle>)
            }
        })
    }
}

/// One probe's lifetime: what it shows, and how many updates it has taken.
struct ProbeState {
    probe: ProbeProps,
    source: Source,
    context: PluginContext,
    generation: u64,
    port_assigned: bool,
    file: Option<PathBuf>,
    updates: u64,
    asset: Option<String>,
}

impl ProbeState {
    /// Resolves the asset and writes the page, if the probe has them.
    async fn render(&mut self) -> Result<(), PluginError> {
        self.asset = match &self.probe.asset {
            Some(asset) => Some(self.context.resolve_asset(asset).await?.to_string_lossy().into_owned()),
            None => None,
        };
        if let Some(file) = &self.file {
            let label = &self.probe.label;
            tokio::fs::write(file, format!("<!doctype html><title>{label}</title><p>{label}</p>\n"))
                .await
                .map_err(|error| PluginError::new(error.to_string()))?;
        }
        Ok(())
    }

    fn input(&self) -> ObsInput {
        let browser = self.context.input_kinds().contains("browser_source");
        let canvas = self.context.canvas();
        let probe = json!({
            "label": self.probe.label,
            "loads": LOADS.load(Ordering::Relaxed),
            "generation": self.generation,
            "updates": self.updates,
            "canvas": format!("{}x{}", js_number_string(canvas.width), js_number_string(canvas.height)),
            // OBS cannot keep a null in settings (it reads back as {}), so no asset is "".
            "asset": self.asset.clone().unwrap_or_default(),
            "portAssigned": self.port_assigned,
        });
        let mut settings = JsonObject::new();
        if !browser {
            settings.insert("width".into(), number(self.source.size.width));
            settings.insert("height".into(), number(self.source.size.height));
            settings.insert("vignette_probe".into(), probe);
            return ObsInput { kind: "color_source_v3".into(), settings, audio: false };
        }
        match &self.file {
            Some(file) => {
                settings.insert("is_local_file".into(), true.into());
                settings.insert("local_file".into(), file.to_string_lossy().into_owned().into());
            }
            None => {
                let url = match &self.probe.frame {
                    Some(frame) => self.context.frame_url(frame, &self.source.id, None).unwrap_or_default(),
                    None => "about:blank".into(),
                };
                settings.insert("url".into(), url.into());
            }
        }
        settings.insert("width".into(), number(self.source.size.width));
        settings.insert("height".into(), number(self.source.size.height));
        settings.insert("vignette_probe".into(), probe);
        ObsInput { kind: "browser_source".into(), settings, audio: true }
    }

    /// Marks a moment of the probe's lifetime with a vendor request about its input. A real OBS
    /// has no such vendor, and a disposed input may be gone; the mark is best effort.
    async fn mark(&self, lifecycle: &str) {
        let mut data = JsonObject::new();
        data.insert("vendorName".into(), VENDOR.into());
        data.insert("requestType".into(), "probe".into());
        data.insert("requestData".into(), json!({ "lifecycle": lifecycle, "label": self.probe.label }));
        let _ = self.context.request(&self.source.id, "CallVendorRequest", data).await;
    }
}

impl ObsHandle for ProbeState {
    fn input(&self) -> ObsInput {
        ProbeState::input(self)
    }

    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async move {
            let next: ProbeProps = props(&source)?;
            if next.fail == "update" {
                return Err(PluginError::new("The probe failed to update, on purpose."));
            }
            self.probe = next;
            self.source = source;
            self.updates += 1;
            self.render().await?;
            self.mark("update").await;
            Ok(Updated::Applied)
        })
    }

    fn event(&mut self, event: ShowEvent) -> BoxFuture<'_, ()> {
        Box::pin(async move { self.mark(&format!("event:{}", event.kind.as_str())).await })
    }

    fn dispose(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move { self.mark("dispose").await })
    }
}

/// A probe whose props ask to be re-created on change: no `update`.
struct RecreatingProbe(ProbeState);

impl ObsHandle for RecreatingProbe {
    fn input(&self) -> ObsInput {
        self.0.input()
    }

    fn event(&mut self, event: ShowEvent) -> BoxFuture<'_, ()> {
        Box::pin(async move { self.0.mark(&format!("event:{}", event.kind.as_str())).await })
    }

    fn dispose(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move { self.0.mark("dispose").await })
    }
}
