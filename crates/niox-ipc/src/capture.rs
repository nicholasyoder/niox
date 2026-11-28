//! A hotkey capture under way, as nioxd hands it to the server.

use std::sync::mpsc::Receiver;

/// A hotkey capture started by [`Handler::capture_hotkey`]: the captured
/// keys arrive on [`Capture::keys`]. Dropping it cancels the capture if
/// it hasn't finished, so a request that times out or whose connection
/// closes doesn't leave keys swallowed.
///
/// [`Handler::capture_hotkey`]: crate::Handler::capture_hotkey
pub struct Capture {
    keys: Receiver<Vec<u16>>,
    cancel: Option<Box<dyn FnOnce() + Send>>,
}

impl Capture {
    /// `keys` yields the captured keys once; `cancel` runs when the
    /// capture is dropped.
    pub fn new(keys: Receiver<Vec<u16>>, cancel: impl FnOnce() + Send + 'static) -> Self {
        Self {
            keys,
            cancel: Some(Box::new(cancel)),
        }
    }

    pub fn keys(&self) -> &Receiver<Vec<u16>> {
        &self.keys
    }
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capture").finish_non_exhaustive()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel();
        }
    }
}
