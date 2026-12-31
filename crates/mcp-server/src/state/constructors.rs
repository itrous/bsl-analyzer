use std::path::PathBuf;

use super::{EmbeddingPrefixes, SharedState, WorkspaceInitError};

impl SharedState {
    /// Construct workspace state with all rebuildable derived files rooted in `cache`.
    pub fn workspace_with_cache(
        source_dir: PathBuf,
        cache: crate::cache::WorkspaceCacheLayout,
        platform: bsl_platform::ProcessPlatform,
    ) -> Result<Self, WorkspaceInitError> {
        Self::workspace_with_cache_and_prefixes(source_dir, cache, None, platform)
    }

    /// Construct workspace state with the embedding input profile frozen by its launcher.
    pub fn workspace_with_cache_and_prefixes(
        source_dir: PathBuf,
        cache: crate::cache::WorkspaceCacheLayout,
        frozen_prefixes: Option<EmbeddingPrefixes>,
        platform: bsl_platform::ProcessPlatform,
    ) -> Result<Self, WorkspaceInitError> {
        Self::workspace_with_cache_and_prefixes_impl(
            source_dir,
            cache,
            frozen_prefixes,
            false,
            platform,
        )
    }

    /// Construct the common disk owner without starting graph/search consumers.
    /// The first MCP workspace session activates those consumers through
    /// [`SharedState::ensure_workspace_services`].
    pub fn shared_workspace_with_cache_and_prefixes(
        source_dir: PathBuf,
        cache: crate::cache::WorkspaceCacheLayout,
        frozen_prefixes: Option<EmbeddingPrefixes>,
        platform: bsl_platform::ProcessPlatform,
    ) -> Result<Self, WorkspaceInitError> {
        Self::workspace_with_cache_and_prefixes_impl(
            source_dir,
            cache,
            frozen_prefixes,
            true,
            platform,
        )
    }
}
