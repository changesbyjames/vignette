//! What the engine hands the compositor and the mixer: the applied revision's active scene, with
//! each item's and audible source's live outputs.

use std::sync::{Arc, RwLock};

use tokio::sync::watch;
use vignette_target::stream::{AudioChannel, Item, Mix, Size};

use crate::audio::AudioRing;
use crate::video::VideoSlot;

/// One item to draw, bottom first.
#[derive(Debug)]
pub(crate) struct RenderItem {
    pub(crate) item: Item,
    pub(crate) source_size: Size,
    pub(crate) video: Arc<VideoSlot>,
}

/// One source's channel to mix.
#[derive(Debug)]
pub(crate) struct AudioInput {
    pub(crate) source_id: String,
    pub(crate) channel: AudioChannel,
    pub(crate) ring: Arc<AudioRing>,
}

/// The applied revision, as the compositor and the mixer see it.
#[derive(Debug, Default)]
pub(crate) struct RenderState {
    pub(crate) revision: i64,
    pub(crate) items: Vec<RenderItem>,
    /// Channels heard in the output.
    pub(crate) audio: Vec<AudioInput>,
    /// Every other source's sound, drained so it does not pile up.
    pub(crate) silent: Vec<Arc<AudioRing>>,
    pub(crate) mix: Option<Mix>,
}

/// The render state, shared, and the newest revision a composited frame has shown.
#[derive(Debug)]
pub(crate) struct Shared {
    state: RwLock<Arc<RenderState>>,
    pub(crate) rendered: watch::Sender<i64>,
}

impl Shared {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self { state: RwLock::new(Arc::default()), rendered: watch::Sender::new(0) })
    }

    pub(crate) fn current(&self) -> Arc<RenderState> {
        Arc::clone(&self.state.read().expect("render state"))
    }

    pub(crate) fn publish(&self, state: RenderState) {
        *self.state.write().expect("render state") = Arc::new(state);
    }
}
