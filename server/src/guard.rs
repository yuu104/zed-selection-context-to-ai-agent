//! A counter that stays correct even when a thread panics.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Counts something for as long as it is alive.
///
/// Incrementing and decrementing by hand around a thread body loses the
/// decrement if that body panics, and the count then only ever climbs until the
/// limit it guards refuses everything.
pub struct Counted(Arc<AtomicUsize>);

impl Counted {
    pub fn acquire(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(counter)
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_on_drop() {
        let counter = Arc::new(AtomicUsize::new(0));
        {
            let _held = Counted::acquire(Arc::clone(&counter));
            assert_eq!(counter.load(Ordering::Relaxed), 1);
        }
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn releases_even_when_the_thread_panics() {
        let counter = Arc::new(AtomicUsize::new(0));
        let held = Arc::clone(&counter);
        let _ = std::thread::spawn(move || {
            let _guard = Counted::acquire(held);
            panic!("boom");
        })
        .join();
        assert_eq!(
            counter.load(Ordering::Relaxed),
            0,
            "a panicking thread leaked its slot"
        );
    }
}
