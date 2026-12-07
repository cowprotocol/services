use {
    crate::LeaderLock,
    std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// A lock whose leadership the test flips through the shared flag. All its
/// leadership is one term.
pub struct ScriptedLeaderLock(pub Arc<AtomicBool>);

#[async_trait::async_trait]
impl LeaderLock for ScriptedLeaderLock {
    fn leader_term(&self) -> Option<u64> {
        self.0.load(Ordering::Acquire).then_some(0)
    }

    fn take_errors(&self) -> u64 {
        0
    }

    async fn release(self: Box<Self>) {}
}
