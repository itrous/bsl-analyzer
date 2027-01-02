//! Incremental projection with per-pass wall times, not sums of Rayon worker times.
use super::*;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct IndexPass {
    pub cache: Option<hir::graph_index::DeclarationCache>,
    pub stats: hir::graph_index::DeclarationStats,
    pub open: Duration,
    pub extract: Duration,
    pub merge: Duration,
    pub clear: Duration,
    pub order: Duration,
    pub db_drop: Duration,
    pub lazy_reads: u64,
    pub warmups: Vec<Vec<ide_db::database::WarmStats>>,
    pub pool_misses: usize,
}

/// Only the cached index runner owns both warm-up steps. Other consumers
/// require the usual eagerly prepared database.
pub enum BatchPurpose<'a> {
    Standard,
    CachedGraphIndex { text_lengths: &'a mut Vec<usize> },
}

type ProjectionOpener<'a> = dyn FnMut(&[ModuleId], BatchPurpose<'_>) -> RootDatabaseImpl + 'a;

#[allow(
    clippy::too_many_arguments,
    reason = "the same distinct borrowed channels as the full build it mirrors; \
              the two signatures are read side by side and are kept alike"
)]
pub fn reproject_with_index(
    all_modules: &[ModuleId],
    changed: &[ModuleId],
    paths: &FxHashMap<FileId, String>,
    workspace_root: Option<&Path>,
    mdo_files: &hir::graph_index::MdoFiles,
    batches: &[&[ModuleId]],
    open_batch: &mut ProjectionOpener<'_>,
    ticker: Option<&GraphBuildTicker>,
    pass: &mut IndexPass,
) -> Result<ReprojectedRows, Box<dyn std::error::Error + Send + Sync>> {
    debug_assert_eq!(
        batches.iter().map(|batch| batch.len()).sum::<usize>(),
        all_modules.len(),
        "the batches must cover every module exactly once"
    );
    let pool = rayon::ThreadPoolBuilder::new().build()?;
    let batches_total = batches.len();
    let note = |phase: &str, batch_idx: usize, batch: &[ModuleId]| {
        if let Some(ticker) = ticker {
            let first =
                batch.first().and_then(|m| paths.get(&m.file_id)).map_or("", String::as_str);
            ticker.note(phase, batch_idx, batches_total, first);
        }
    };

    // Full index over every module: a changed module's qualified/manager call into an
    // unchanged module must still resolve, so the index cannot be limited to `changed`.
    // The same batch runners as the full build → the same stall class; hence the
    // same heartbeat.
    let mut index = GraphIndex::new();
    for (i, &batch) in batches.iter().enumerate() {
        note("reproject_index", i, batch);
        if i == 0 {
            if let Some(cache) = pass.cache.as_mut() {
                cache.prepare(paths, &mut pass.stats);
            }
        }
        let start = Instant::now();
        let mut lengths = Vec::new();
        let purpose = if pass.cache.is_some() {
            BatchPurpose::CachedGraphIndex { text_lengths: &mut lengths }
        } else {
            BatchPurpose::Standard
        };
        let db = open_batch(batch, purpose);
        pass.open += start.elapsed();
        let reads = || {
            ide_db::base_db::SourceDatabase::frozen_file_content_snapshot(&db)
                .map_or(0, |s| s.lazy_disk_reads())
        };
        let before = reads();
        let (extract, merge) = match pass.cache.as_mut() {
            Some(cache) => index.add_batch_cached(
                &ide_db::RayonBatchExecutor(&pool),
                &db,
                batch,
                &lengths,
                cache,
                &mut pass.stats,
            ),
            None => index.add_batch_timed(&ide_db::RayonBatchExecutor(&pool), &db, batch),
        };
        if pass.cache.is_some() {
            let (stats, misses) = db.take_graph_warmup();
            pass.warmups.push(stats);
            pass.pool_misses += misses;
        }
        pass.extract += extract;
        pass.merge += merge;
        let start = Instant::now();
        clear_node_caches(&pool);
        pass.clear += start.elapsed();
        let start = Instant::now();
        pass.lazy_reads += reads() - before;
        drop(db);
        pass.db_drop += start.elapsed();
    }

    // The encoder strips the same rel from the same walked paths, so it has to be given the
    // same root — otherwise a link in the declared spelling would leave the build minting
    // basenames while everything served here minted the real rel.
    let order = Instant::now();
    let strip_root = workspace_root.map(StripRoot::resolve);
    let encoder = GraphRowEncoder::new(
        &index,
        paths,
        strip_root.as_ref().map(StripRoot::resolved),
        mdo_files,
    );
    let changed_set: FxHashSet<ModuleId> = changed.iter().copied().collect();

    // Phase A — method nodes for the changed modules only, in the order the full build
    // writes them: the store keeps the first row of a shared id, so this keeps the same
    // namesake a full build keeps.
    let mut nodes: Vec<NodeRow> = encoder
        .selected_method_nodes(&changed_set)
        .map(|m| encoder.node_row(&GraphNode::Method(m)))
        .collect();

    pass.order = order.elapsed();
    // Phase B — project the changed modules' edges (call pass then query pass, the
    // fold's order) over one database holding just their texts, with a fresh state.
    // Definitions come from the same inventory as the full build. Only
    // unresolved owners require the caller's cross-module casing checks.
    note("reproject_edges", 0, changed);
    let db = open_batch(changed, BatchPurpose::Standard);
    let mut state = GraphBuildState::for_db(&db);
    let (call_proj, query_refs) = project_batch_call_edges_with_query_refs(
        &ide_db::RayonBatchExecutor(&pool),
        &db,
        changed,
        &index,
        &mut state,
        &Default::default(),
    );
    if let Some(module) = call_proj.notify_projection_incomplete.first() {
        return Err(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("notify projection incomplete for module {module:?}; refusing persistent graph update"),
        )));
    }
    let mut dynamic_queries = Vec::new();
    completeness::encode_dynamic_queries(&query_refs, &encoder, paths, &mut dynamic_queries);
    let mut projected = call_proj.edges;
    projected.extend(project_collected_batch_query_edges(&query_refs, &mut state));

    let mut seen_aux: FxHashSet<String> = FxHashSet::default();
    let mut edges: Vec<EdgeRow> = Vec::with_capacity(projected.len());
    for edge in &projected {
        for endpoint in [&edge.from, &edge.to] {
            // Method endpoints are covered by Phase A (changed) or already in the store
            // (unchanged target) — never re-emitted here.
            if matches!(endpoint, GraphNode::Method(_)) {
                continue;
            }
            let row = encoder.node_row(endpoint);
            if seen_aux.insert(row.id.clone()) {
                nodes.push(row);
            }
        }
        edges.push(encoder.edge_row(edge));
    }

    let sig_hashes: FxHashMap<ModuleId, u64> =
        changed.iter().filter_map(|&m| index.module_sig_hash(m).map(|h| (m, h))).collect();
    let casing_variant_objects = unresolved_variants(&state);

    let mut unresolved_calls = Vec::new();
    completeness::encode_unresolved_calls(
        call_proj.unresolved,
        call_proj.unresolved_without_body,
        paths,
        &mut unresolved_calls,
    );

    let mut dynamic_calls = Vec::new();
    completeness::encode_dynamic_calls(
        call_proj.dynamic_calls,
        &encoder,
        paths,
        &mut dynamic_calls,
    );

    Ok(ReprojectedRows {
        declared_names: state.into_declared_names(),
        nodes,
        edges,
        sig_hashes,
        casing_variant_objects,
        unresolved_calls,
        dynamic_calls,
        dynamic_queries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hir::graph_index::{DeclarationCache, DeclarationStats};
    use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
    use vfs::{file_set::FileSet, VfsPath};

    fn digest(text: &str) -> [u8; 32] {
        let mut result = [0; 32];
        result[..8].copy_from_slice(&ide_db::base_db::content_revision(text).to_le_bytes());
        result
    }

    #[test]
    fn declaration_cache_preserves_ranges_dispatch_and_unread_barriers() {
        let modules = [ModuleId::new(FileId(0)), ModuleId::new(FileId(1))];
        let mut cache = DeclarationCache::new(1024 * 1024, digest);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let body = "Процедура Тест() Экспорт\nКонецПроцедуры";
        let paths = FxHashMap::from_iter([
            (FileId(0), "/src/A.bsl".to_owned()),
            (FileId(1), "/src/B.bsl".to_owned()),
        ]);
        let shifted = format!("// сдвиг\n{body}");
        let annotated = format!("&НаКлиенте\n{body}");
        let mut previous = 0;
        for (text, expected) in [
            (Some(body), 0),
            (Some(body), 2),
            (Some(shifted.as_str()), 1),
            (Some(annotated.as_str()), 1),
            (None, 1),
            (Some(body), 1),
        ] {
            let mut db = RootDatabaseImpl::new();
            let mut files = FileSet::new();
            for (&id, path) in &paths {
                files.insert(id, VfsPath::new(path));
            }
            let root = SourceRootId(0);
            db.set_source_root(root, SourceRoot::new_local(files));
            for m in modules {
                db.set_file_source_root(m.file_id, root);
            }
            db.set_file_text(FileId(1), body);
            if let Some(text) = text {
                db.set_file_text(FileId(0), text);
            } else {
                db.set_file_unreadable(FileId(0));
            }
            let mut index = GraphIndex::new();
            let mut stats = DeclarationStats::default();
            cache.prepare(&paths, &mut stats);
            db.observe_graph_warmup();
            index.add_batch_cached(
                &ide_db::RayonBatchExecutor(&pool),
                &db,
                &modules,
                &[text.map_or(0, str::len), body.len()],
                &mut cache,
                &mut stats,
            );
            let (warm, misses) = db.take_graph_warmup();
            assert_eq!(warm.len(), 1);
            assert_eq!(warm[0].modules, modules.len());
            assert_eq!(misses, 0);
            assert_eq!(stats.hits, expected);
            assert_eq!(stats.hits + stats.misses, 2);
            assert_eq!(stats.unread, usize::from(text.is_none()));
            let reference = GraphIndex::build(&db, &modules);
            for m in modules {
                assert_eq!(index.module_method_entries(m), reference.module_method_entries(m));
                assert_eq!(index.module_layout_hash(m), reference.module_layout_hash(m));
                assert_eq!(index.module_sig_hash(m), reference.module_sig_hash(m));
            }
            if expected == 2 {
                assert_eq!(previous, stats.bytes);
            }
            previous = stats.bytes;
        }
    }
}
