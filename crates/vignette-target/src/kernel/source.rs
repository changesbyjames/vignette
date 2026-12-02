//! One source's task: it owns the source's handle and works through its mailbox in order.

use std::collections::VecDeque;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{KernelHandle, Medium, Updated, same_source};
use crate::stream::{ShowEvent, Source};

/// What the kernel sends a source's task.
pub(super) enum SourceCommand {
    /// Be this source, as of `revision`; reported when done.
    Want {
        source: Source,
        revision: i64,
    },
    Event(ShowEvent),
    Shown(bool),
    /// Dispose the handle and end.
    Dispose,
}

pub(super) struct SourceTask<M: Medium> {
    medium: Arc<M>,
    id: String,
    mailbox: mpsc::UnboundedReceiver<SourceCommand>,
    /// Cancelled when the source goes: a create in flight is abandoned.
    cancel: CancellationToken,
    handle: Option<M::Handle>,
    /// The source the handle reflects.
    current: Option<Source>,
    /// Whether the source is shown, and what the handle was last told.
    shown: Option<bool>,
    told: Option<bool>,
}

impl<M: Medium> SourceTask<M> {
    pub(super) fn new(
        medium: Arc<M>,
        id: String,
        mailbox: mpsc::UnboundedReceiver<SourceCommand>,
        cancel: CancellationToken,
    ) -> Self {
        Self { medium, id, mailbox, cancel, handle: None, current: None, shown: None, told: None }
    }

    /// Works through the mailbox until told to dispose (or the kernel is gone), reporting each
    /// wanted source's outcome with its revision.
    pub(super) async fn run(mut self, report: impl Fn(i64, Result<M::Presentation, String>) + Send + 'static) {
        let mut queue = VecDeque::new();
        loop {
            if queue.is_empty() {
                match self.mailbox.recv().await {
                    Some(command) => queue.push_back(command),
                    None => break,
                }
            }
            while let Ok(command) = self.mailbox.try_recv() {
                queue.push_back(command);
            }
            let Some(command) = queue.pop_front() else { continue };
            match command {
                SourceCommand::Want { source, revision } => {
                    // A later source supersedes this one, unless events come between: they are for
                    // this one, so it is applied first.
                    let superseded = queue
                        .iter()
                        .find(|command| matches!(command, SourceCommand::Want { .. } | SourceCommand::Event(_)))
                        .is_some_and(|command| matches!(command, SourceCommand::Want { .. }));
                    if superseded {
                        continue;
                    }
                    let outcome = self.want(source).await;
                    report(revision, outcome);
                }
                SourceCommand::Event(event) => {
                    if let Some(handle) = self.handle.as_mut() {
                        handle.event(event).await;
                    }
                }
                SourceCommand::Shown(shown) => {
                    self.shown = Some(shown);
                    self.tell_shown(false);
                }
                SourceCommand::Dispose => break,
            }
        }
        if let Some(handle) = self.handle.take() {
            handle.dispose().await;
        }
    }

    async fn want(&mut self, source: Source) -> Result<M::Presentation, String> {
        let Some(handle) = self.handle.as_mut() else {
            let handle = create(&self.medium, &self.cancel, &self.id, source.clone()).await?;
            self.handle = Some(handle);
            self.current = Some(source);
            self.tell_shown(true);
            return Ok(self.present());
        };
        if self.current.as_ref().is_some_and(|current| same_source(current, &source)) {
            return Ok(self.present());
        }
        match handle.update(source.clone()).await {
            Ok(Updated::Applied) => {
                self.current = Some(source);
                Ok(self.present())
            }
            Ok(Updated::Recreate) => {
                let replacement = create(&self.medium, &self.cancel, &self.id, source.clone()).await;
                if let Some(previous) = self.handle.take() {
                    previous.dispose().await;
                }
                self.current = None;
                let handle = replacement?;
                self.handle = Some(handle);
                self.current = Some(source);
                self.tell_shown(true);
                Ok(self.present())
            }
            Err(error) => {
                // A failed update leaves no handle: the source is tried again when it changes.
                if let Some(previous) = self.handle.take() {
                    previous.dispose().await;
                }
                self.current = None;
                Err(error)
            }
        }
    }

    fn present(&self) -> M::Presentation {
        self.medium.present(self.handle.as_ref().expect("a handle is present when presented"))
    }

    /// Tells the handle whether it is shown, when that changed (or it is new).
    fn tell_shown(&mut self, new_handle: bool) {
        let (Some(handle), Some(shown)) = (self.handle.as_mut(), self.shown) else { return };
        if new_handle || self.told != Some(shown) {
            handle.shown(shown);
            self.told = Some(shown);
        }
    }
}

/// Creates a handle, unless the source goes first. (Borrowing only what is `Sync`, so the task's
/// future stays `Send` while handles need not be `Sync`.)
async fn create<M: Medium>(
    medium: &Arc<M>,
    cancel: &CancellationToken,
    id: &str,
    source: Source,
) -> Result<M::Handle, String> {
    let created = medium.create(source);
    tokio::select! {
        () = cancel.cancelled() => Err(format!("source '{id}' was removed while it was created")),
        created = created => created,
    }
}
