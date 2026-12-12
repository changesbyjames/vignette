//! Talking to OBS: the obs-websocket client, its generated requests, and the names the runtime
//! gives the resources it manages.

pub mod client;
#[rustfmt::skip]
pub mod protocol;

pub use client::{BatchRequest, BatchResponse, ConnectionInfo, ObsClient, ObsError, ObsEvent, Request};

/// obs-websocket's `ResourceNotFound` status. OBS frees an input when the last scene item showing
/// it goes, a moment after the request that removed the item, so a resource can vanish between
/// two requests about it.
pub const RESOURCE_NOT_FOUND: u16 = 600;
/// obs-websocket's `NotReady` status: OBS cannot perform the request yet.
pub const NOT_READY: u16 = 207;
/// The close code of a session OBS invalidated; reconnecting would be refused.
pub const SESSION_INVALIDATED: u16 = 4011;
