//! Serve-mode signal supervision (`SIGINT` / `SIGTERM`) with clean thread teardown (M1/T03).
//!
//! Deliberately separate from `crate::system_quit`:
//! - First `SIGINT` or `SIGTERM` initiates graceful server shutdown (stops admission, settles
//!   active work without implying cancellation or document recovery).
//! - Second `SIGINT` or `SIGTERM` emulates the OS default disposition for immediate termination.
//! - Normal shutdown closes the signal iterator handle and joins the listener thread cleanly so
//!   repeated startup/shutdown cycles leave zero dangling threads.

#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::thread::JoinHandle;

/// Owned handle to the serve-mode signal listener thread.
pub struct SignalGuard {
    #[cfg(unix)]
    handle: signal_hook::iterator::Handle,
    #[cfg(unix)]
    thread: Option<JoinHandle<()>>,
}

impl SignalGuard {
    /// Install serve-mode signal handling for `SIGINT` and `SIGTERM`.
    #[cfg(unix)]
    pub fn install(on_shutdown: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        use signal_hook::consts::{SIGINT, SIGTERM};
        use signal_hook::iterator::Signals;

        let mut signals = Signals::new([SIGINT, SIGTERM])?;
        let handle = signals.handle();
        let first_seen = Arc::new(AtomicBool::new(false));
        let thread = std::thread::Builder::new().name("solidcraft-serve-signals".into()).spawn(move || {
            for signal in signals.forever() {
                if first_seen.swap(true, Ordering::SeqCst) {
                    // Second signal: restore and invoke OS default immediate termination.
                    let _ = signal_hook::low_level::emulate_default_handler(signal);
                } else {
                    log::info!(
                        "serve: signal {signal} received; stopping new admission and waiting for active work to settle (in-memory session; recovery unavailable at M1/T03)"
                    );
                    on_shutdown();
                }
            }
        })?;
        Ok(Self { handle, thread: Some(thread) })
    }

    #[cfg(not(unix))]
    pub fn install(_on_shutdown: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        Ok(Self {})
    }

    /// Stop listening for signals and join the listener thread deterministically.
    pub fn stop(mut self) {
        self.stop_inner();
    }

    #[cfg(unix)]
    fn stop_inner(&mut self) {
        self.handle.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    #[cfg(not(unix))]
    fn stop_inner(&mut self) {}
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        self.stop_inner();
    }
}
