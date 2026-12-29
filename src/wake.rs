//! Lets background threads wake the window the moment their result is ready,
//! so it does not wait for the next timer tick.

use std::sync::Mutex;
use std::task::Waker;

static STATE: Mutex<(u64, Option<Waker>)> = Mutex::new((0, None));

/// Tells the window that a result it is waiting for has arrived.
pub(crate) fn notify() {
    let waker = {
        let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
        state.0 = state.0.wrapping_add(1);
        state.1.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

/// Remembers which notifications its owner has already handled. There is one
/// window, so only the latest listener is woken.
#[cfg(feature = "gui")]
pub(crate) struct Listener {
    seen: u64,
}

#[cfg(feature = "gui")]
impl Listener {
    pub(crate) fn new() -> Self {
        let state = STATE.lock().unwrap_or_else(|error| error.into_inner());
        Self { seen: state.0 }
    }

    /// Ready once something was notified since the last time this was ready.
    pub(crate) fn poll(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
        if state.0 != self.seen {
            self.seen = state.0;
            return std::task::Poll::Ready(());
        }
        state.1 = Some(cx.waker().clone());
        std::task::Poll::Pending
    }
}

#[cfg(all(test, feature = "gui"))]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Wake};

    struct Flag(AtomicBool);

    impl Wake for Flag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_notification_wakes_a_waiting_listener() {
        let flag = Arc::new(Flag(AtomicBool::new(false)));
        let waker = Waker::from(Arc::clone(&flag));
        let mut cx = Context::from_waker(&waker);
        let mut listener = Listener::new();
        // Scans in other tests notify too, so wait until nothing is pending.
        while listener.poll(&mut cx).is_ready() {}
        notify();
        assert!(flag.0.load(Ordering::SeqCst));
        assert!(listener.poll(&mut cx).is_ready());
    }
}
