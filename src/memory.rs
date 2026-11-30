//! Return freed allocator pages after a completed block; no index data is accessed.

#[cfg(all(target_os = "linux", target_env = "gnu"))]
use std::time::{Duration, Instant};

/// An allocator maintenance interval shared across a synchronization pass.
#[derive(Default)]
pub struct HeapReclaimer {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    last_trim: Option<Instant>,
}

impl HeapReclaimer {
    /// Run outside the transaction and off Tokio's async workers, at most once a minute.
    pub async fn after_commit(&mut self) {
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        {
            if self
                .last_trim
                .is_some_and(|last| last.elapsed() < Duration::from_secs(60))
            {
                return;
            }
            self.last_trim = Some(Instant::now());
            let started = Instant::now();
            match tokio::task::spawn_blocking(release_unused_heap).await {
                Ok(Some(released)) => log::info!(
                    "Heap reclaim after committed block: released={released}, {:.2}ms",
                    started.elapsed().as_secs_f64() * 1000.0
                ),
                Ok(None) => {}
                Err(error) => log::warn!("Heap reclaim worker failed: {error}"),
            }
        }
    }
}

/// Ask glibc to release whole free pages in its arenas, retaining a small heap tail.
/// Live allocations, including redb's page cache, are retained. Other allocators
/// and platforms need their own APIs, so they deliberately do nothing here.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn release_unused_heap() -> Option<bool> {
    extern "C" {
        fn malloc_trim(pad: usize) -> std::ffi::c_int;
    }
    // SAFETY: glibc documents malloc_trim as MT-Safe. The size_t argument has
    // usize's ABI on this target. Only allocator-owned free pages are released;
    // no pointers, database handles, or live Rust allocations are supplied.
    Some(unsafe { malloc_trim(128 * 1024) != 0 })
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn release_unused_heap() -> Option<bool> {
    None
}
