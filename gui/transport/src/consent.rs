use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Revocable consent access tied to its original foreground source.
#[derive(Clone)]
pub struct ConsentAccess {
    foreground: Arc<AtomicBool>,
    current: Arc<AtomicBool>,
}

impl ConsentAccess {
    /// Bind consent access to a source revoked synchronously on loss of eligibility.
    pub fn new(foreground: Arc<AtomicBool>) -> Self {
        Self {
            foreground,
            current: Arc::new(AtomicBool::new(true)),
        }
    }

    /// Whether the original source remains eligible and this access has not been revoked.
    pub fn is_current(&self) -> bool {
        self.foreground.load(Ordering::Acquire) && self.current.load(Ordering::Acquire)
    }

    /// Fence subsequent OS access or native dispatch through this access and its clones.
    pub fn revoke(&self) {
        self.current.store(false, Ordering::Release);
    }
}
