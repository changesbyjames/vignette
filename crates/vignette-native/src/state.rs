//! What the engine hands the compositor and the mixer: every layer's applied revision, its active
//! scene's items and its audible sources' live outputs, stacked into one program, bottom layer
//! first. A runtime following one show has one layer.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::watch;
use vignette_target::stream::{AudioChannel, Item, Mix, Rect, Size};

use crate::audio::AudioRing;
use crate::video::VideoSlot;

/// One item to draw, bottom first.
#[derive(Debug, Clone)]
pub(crate) struct RenderItem {
    pub(crate) item: Item,
    pub(crate) source_size: Size,
    pub(crate) video: Arc<VideoSlot>,
}

/// One source's channel to mix.
#[derive(Debug, Clone)]
pub(crate) struct AudioInput {
    pub(crate) source_id: String,
    pub(crate) channel: AudioChannel,
    pub(crate) ring: Arc<AudioRing>,
}

/// One layer's applied revision: its show's active scene and sound, laid out in its canvas.
#[derive(Debug, Default)]
pub(crate) struct LayerRender {
    /// The show's canvas, `[width, height]`; none before its setup.
    pub(crate) canvas: Option<[f64; 2]>,
    pub(crate) items: Vec<RenderItem>,
    /// Channels heard in the output.
    pub(crate) audio: Vec<AudioInput>,
    /// Every other source's sound, drained so it does not pile up.
    pub(crate) silent: Vec<Arc<AudioRing>>,
    pub(crate) mix: Option<Mix>,
}

/// One layer's sound: its channels, mixed, then its show's mix.
#[derive(Debug, Default)]
pub(crate) struct Bus {
    /// The layer's ID, which keys its limiter.
    pub(crate) id: String,
    pub(crate) audio: Vec<AudioInput>,
    pub(crate) mix: Option<Mix>,
}

/// The program, as the compositor and the mixer see it: every layer, bottom first.
#[derive(Debug, Default)]
pub(crate) struct RenderState {
    /// Counts the program's changes; the compositor reports the last one it showed.
    pub(crate) revision: i64,
    /// Every layer's items, bottom layer first, each fitted into the program's canvas.
    pub(crate) items: Vec<RenderItem>,
    /// One bus per layer.
    pub(crate) buses: Vec<Bus>,
    /// Sound to drain unheard.
    pub(crate) silent: Vec<Arc<AudioRing>>,
}

/// The layers as published, and the order they stack in.
#[derive(Debug, Default)]
struct Layers {
    order: Vec<String>,
    /// The canvas the program is drawn in, once the pipeline renders one.
    layout: Option<[f64; 2]>,
    renders: HashMap<String, Arc<LayerRender>>,
    revision: i64,
}

/// The render state, shared, and the newest program revision a composited frame has shown.
#[derive(Debug)]
pub(crate) struct Shared {
    state: RwLock<Arc<RenderState>>,
    layers: Mutex<Layers>,
    pub(crate) rendered: watch::Sender<i64>,
}

impl Shared {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: RwLock::new(Arc::default()),
            layers: Mutex::new(Layers { order: vec![String::new()], ..Layers::default() }),
            rendered: watch::Sender::new(0),
        })
    }

    pub(crate) fn current(&self) -> Arc<RenderState> {
        Arc::clone(&self.state.read().expect("render state"))
    }

    /// Replaces one layer's render; returns the program revision that shows it.
    pub(crate) fn publish(&self, layer: &str, render: LayerRender) -> i64 {
        let mut layers = self.layers.lock().expect("layers");
        layers.renders.insert(layer.to_owned(), Arc::new(render));
        self.rebuild(&mut layers)
    }

    /// Drops one layer's render.
    pub(crate) fn remove(&self, layer: &str) -> i64 {
        let mut layers = self.layers.lock().expect("layers");
        layers.renders.remove(layer);
        self.rebuild(&mut layers)
    }

    /// Stacks the layers in `order`, bottom first; a layer not named is not drawn or heard.
    pub(crate) fn set_order(&self, order: Vec<String>) -> i64 {
        let mut layers = self.layers.lock().expect("layers");
        layers.order = order;
        self.rebuild(&mut layers)
    }

    /// Draws the program in `layout`, the pipeline's canvas: every layer is fitted into it.
    pub(crate) fn set_layout(&self, layout: Option<[f64; 2]>) -> i64 {
        let mut layers = self.layers.lock().expect("layers");
        layers.layout = layout;
        self.rebuild(&mut layers)
    }

    /// The bottom layer's canvas that has one.
    #[cfg(test)]
    pub(crate) fn canvas(&self) -> Option<[f64; 2]> {
        let layers = self.layers.lock().expect("layers");
        layers.order.iter().find_map(|id| layers.renders.get(id).and_then(|render| render.canvas))
    }

    /// Stacks the layers into a new program state. Each layer's items are fitted into the
    /// program's canvas (the pipeline's, else the bottom layer's), centred, when its own differs.
    fn rebuild(&self, layers: &mut Layers) -> i64 {
        layers.revision += 1;
        let program = layers
            .layout
            .or_else(|| layers.order.iter().find_map(|id| layers.renders.get(id).and_then(|render| render.canvas)));
        let mut state = RenderState { revision: layers.revision, ..RenderState::default() };
        for (id, render) in &layers.renders {
            if !layers.order.contains(id) {
                state.silent.extend(render.audio.iter().map(|input| Arc::clone(&input.ring)));
                state.silent.extend(render.silent.iter().cloned());
            }
        }
        for id in &layers.order {
            let Some(render) = layers.renders.get(id) else { continue };
            let fit = match (render.canvas, program) {
                (Some(own), Some(program)) => Fit::of(own, program),
                _ => Fit::IDENTITY,
            };
            state.items.extend(render.items.iter().map(|item| fit.item(item)));
            state.buses.push(Bus { id: id.clone(), audio: render.audio.clone(), mix: render.mix.clone() });
            state.silent.extend(render.silent.iter().cloned());
        }
        *self.state.write().expect("render state") = Arc::new(state);
        layers.revision
    }
}

/// Fits one canvas into another: scaled to fit, centred.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Fit {
    scale: f64,
    x: f64,
    y: f64,
}

impl Fit {
    const IDENTITY: Fit = Fit { scale: 1.0, x: 0.0, y: 0.0 };

    fn of(own: [f64; 2], program: [f64; 2]) -> Self {
        if own == program || own[0] <= 0.0 || own[1] <= 0.0 {
            return Self::IDENTITY;
        }
        let scale = (program[0] / own[0]).min(program[1] / own[1]);
        Self { scale, x: (program[0] - own[0] * scale) / 2.0, y: (program[1] - own[1] * scale) / 2.0 }
    }

    fn rect(&self, rect: &Rect) -> Rect {
        Rect {
            x: rect.x * self.scale + self.x,
            y: rect.y * self.scale + self.y,
            width: rect.width * self.scale,
            height: rect.height * self.scale,
        }
    }

    fn item(&self, render: &RenderItem) -> RenderItem {
        if *self == Self::IDENTITY {
            return render.clone();
        }
        let mut item = render.item.clone();
        item.frame = self.rect(&item.frame);
        item.placement.destination = self.rect(&item.placement.destination);
        item.clip = item.clip.as_ref().map(|clip| self.rect(clip));
        RenderItem { item, ..render.clone() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_smaller_canvas_is_fitted_into_the_programs_centred() {
        let fit = Fit::of([960.0, 540.0], [1920.0, 1080.0]);
        assert_eq!(fit, Fit { scale: 2.0, x: 0.0, y: 0.0 });
        let square = Fit::of([1000.0, 1000.0], [1920.0, 1080.0]);
        assert_eq!(square, Fit { scale: 1.08, x: 420.0, y: 0.0 });
        let rect = square.rect(&Rect { x: 0.0, y: 0.0, width: 1000.0, height: 1000.0 });
        assert_eq!((rect.x, rect.width, rect.height), (420.0, 1080.0, 1080.0));
    }

    #[test]
    fn layers_stack_in_order_and_a_layer_left_out_is_drained() {
        let shared = Shared::new();
        shared.set_order(vec!["grid".into(), "overlay".into()]);
        let bus = |canvas| LayerRender { canvas: Some(canvas), ..LayerRender::default() };
        shared.publish("overlay", bus([1920.0, 1080.0]));
        shared.publish("grid", bus([1280.0, 720.0]));
        shared.publish("gone", bus([640.0, 480.0]));
        let state = shared.current();
        assert_eq!(state.buses.iter().map(|bus| bus.id.as_str()).collect::<Vec<_>>(), ["grid", "overlay"]);
        assert_eq!(shared.canvas(), Some([1280.0, 720.0]));
        let revision = shared.set_order(vec!["overlay".into()]);
        assert_eq!(shared.current().revision, revision);
        assert_eq!(shared.canvas(), Some([1920.0, 1080.0]));
    }
}
