//! Single-owner facade over `notify::RecommendedWatcher` for runtime consumers
//! outside the VFS loader (such as the MCP change hub and worktree sessions).
//!
//! Keeps `notify` dependency and watcher construction confined to `vfs-notify`.

use std::path::Path;

use notify::{RecommendedWatcher, Watcher};

pub use notify::{event, Config, Error, Event, EventKind, EventKindMask, RecursiveMode, Result};

/// Default watcher configuration used by workspace change hubs and worktree
/// sessions: core mutation/rename events plus close-after-write, without
/// following symlinks.
pub fn default_config() -> Config {
    Config::default()
        .with_event_kinds(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE)
        .with_follow_symlinks(false)
}

/// Owned filesystem watcher wrapping `notify::RecommendedWatcher`.
pub struct RawWatcher {
    inner: RecommendedWatcher,
}

impl RawWatcher {
    pub fn new<F>(event_handler: F, config: Config) -> Result<Self>
    where
        F: FnMut(Result<Event>) + Send + 'static,
    {
        let inner = RecommendedWatcher::new(event_handler, config)?;
        Ok(Self { inner })
    }

    pub fn watch(&mut self, path: &Path, recursive_mode: RecursiveMode) -> Result<()> {
        self.inner.watch(path, recursive_mode)
    }

    pub fn unwatch(&mut self, path: &Path) -> Result<()> {
        self.inner.unwatch(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_disables_symlink_following_and_enables_core_events() {
        let cfg = default_config();
        assert!(!cfg.follow_symlinks());
        assert!(cfg.event_kinds().contains(EventKindMask::CORE));
        assert!(cfg.event_kinds().contains(EventKindMask::ACCESS_CLOSE));
    }

    #[test]
    fn raw_watcher_watches_and_unwatches_temp_dir() {
        let dir = stdx::test_temp::tempdir().expect("tempdir");
        let mut watcher = RawWatcher::new(|_| {}, default_config()).expect("create watcher");
        watcher.watch(dir.path(), RecursiveMode::NonRecursive).expect("watch");
        watcher.unwatch(dir.path()).expect("unwatch");
    }
}
