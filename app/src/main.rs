#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod entry;

/// Windows always uses mimalloc: the system heap's per-call cost shows up directly in frame
/// time. Other targets keep their system allocator unless the `mimalloc` feature selects it.
#[cfg(all(any(windows, feature = "mimalloc"), not(feature = "alloc-stats")))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(all(feature = "alloc-stats", any(windows, feature = "mimalloc")))]
#[global_allocator]
static ALLOCATOR: test_alloc::TrackingAllocator<mimalloc::MiMalloc> =
    test_alloc::TrackingAllocator(mimalloc::MiMalloc);

#[cfg(all(feature = "alloc-stats", not(any(windows, feature = "mimalloc"))))]
#[global_allocator]
static ALLOCATOR: test_alloc::TrackingAllocator<std::alloc::System> =
    test_alloc::TrackingAllocator(std::alloc::System);

/// Runs the client through its shared startup and exit dispatch.
fn main() {
    cinnabar::lifecycle::record_launch();
    entry::dispatch();
}
