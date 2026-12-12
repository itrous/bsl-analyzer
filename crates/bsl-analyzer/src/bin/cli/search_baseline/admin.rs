use std::{error::Error, io};

use super::{postgres, SearchBaselineAdminGcArgs, SearchBaselineAdminMigrateArgs};

/// What the operator sees after a migration, one line per applied decision.
///
/// Every index name comes from the report, which carries the name the server stores; deriving it
/// from the schema here would print a literal that does not exist once PostgreSQL truncates it.
fn render_migrate(report: &bsl_search::SemanticHnswReport) -> String {
    let mut lines = Vec::new();
    match &report.outcome {
        bsl_search::SemanticHnswOutcome::IndexReady { index, dimension, build_elapsed } => {
            lines.push(format!(
                "  Semantic HNSW: index {index} (dimension {dimension}, {:.1}s)",
                build_elapsed.as_secs_f64()
            ));
        }
        bsl_search::SemanticHnswOutcome::Off { dropped: true, index } => {
            lines.push(format!("  Semantic HNSW: off (index {index} dropped)"));
        }
        bsl_search::SemanticHnswOutcome::Off { dropped: false, .. } => {
            lines.push("  Semantic HNSW: off (no managed index)".to_owned());
        }
        bsl_search::SemanticHnswOutcome::ExactOnlyNoIdentity => lines.push(
            "  Semantic HNSW: exact-only (embedding identity is not set; run admin migrate again \
             after publish)"
                .to_owned(),
        ),
        bsl_search::SemanticHnswOutcome::ExactOnlyDimension { dimension } => lines.push(format!(
            "  Semantic HNSW: exact-only (dimension {dimension} exceeds the HNSW limit 2000; \
             managed index removed)"
        )),
        bsl_search::SemanticHnswOutcome::SkippedNoVector => {
            lines.push("  Semantic HNSW: skipped (vector extension is unavailable)".to_owned());
        }
    }
    if let Some(value) = &report.maintenance_work_mem {
        lines.push(format!("  maintenance_work_mem: {value}"));
    }
    if let Some(value) = &report.max_parallel_maintenance_workers {
        lines.push(format!("  max_parallel_maintenance_workers: {value}"));
    }
    lines.iter().map(|line| format!("{line}\n")).collect()
}

pub(super) fn gc(
    args: SearchBaselineAdminGcArgs,
    external: Option<&postgres::ExternalBaseline>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let adapter = postgres::build_project_adapter(
        &args.source_dir,
        project_model::PostgresAccessMode::Migrator,
        external,
    )?;
    let report = adapter.garbage_collect(args.execute)?;
    print!("{}", render_gc(&report, args.execute));
    Ok(())
}

fn render_gc(report: &bsl_search::BaselineGcReport, executed: bool) -> String {
    let mut lines = Vec::new();
    if executed {
        lines.push("Shared baseline garbage collection finished.".to_owned());
        lines.push(format!("  Deleted file objects:       {}", report.deleted_file_objects));
        lines.push(format!("  Deleted file object items:  {}", report.deleted_file_object_items));
        lines.push(format!("  Deleted semantic rows:      {}", report.deleted_semantic_embeddings));
        lines.push(format!("  Deleted content objects:    {}", report.deleted_content_objects));
    } else {
        lines.push("Shared baseline garbage collection dry-run.".to_owned());
        lines.push("  Use --execute to apply deletions.".to_owned());
    }
    lines.push(format!("  Orphan file objects:        {}", report.orphan_file_objects));
    lines.push(format!("  Orphan file object items:   {}", report.orphan_file_object_items));
    lines.push(format!("  Orphan semantic rows:       {}", report.orphan_semantic_embeddings));
    lines.push(format!("  Orphan content objects:     {}", report.orphan_content_objects));
    lines.iter().map(|line| format!("{line}\n")).collect()
}

pub(super) fn migrate(
    args: SearchBaselineAdminMigrateArgs,
    external: Option<&postgres::ExternalBaseline>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let project = postgres::load_project(&args.source_dir, external)?;
    let resolved_pg = postgres::resolve_project_url(
        &project.config.search.baseline.postgres,
        project_model::PostgresAccessMode::Migrator,
    )
    .map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("failed to resolve PostgreSQL migrator credentials: {error}"),
        )
    })?;
    let adapter = postgres::build_adapter(
        &resolved_pg.url,
        project.config.search.baseline.postgres.schema.as_deref(),
    )?;
    let schema_label = project
        .config
        .search
        .baseline
        .postgres
        .schema
        .clone()
        .unwrap_or_else(|| "bsl_search".to_owned());

    let embedding = &project.config.search.baseline.embedding;
    let report = adapter.migrate_storage_with(bsl_search::SemanticHnswOptions {
        mode: super::semantic_hnsw_mode_cli_to_domain(args.semantic_hnsw),
        configured_model: embedding.model.as_deref(),
        configured_dimension: embedding.dimension,
    })?;

    println!("PostgreSQL baseline storage is ready.");
    println!("  Schema: {}", schema_label);
    println!("  Role:   migrator");
    print!("{}", render_migrate(&report));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{render_gc, render_migrate};
    use bsl_search::{SemanticHnswOutcome, SemanticHnswReport};
    use std::time::Duration;

    fn hnsw_report(outcome: SemanticHnswOutcome) -> SemanticHnswReport {
        SemanticHnswReport {
            outcome,
            maintenance_work_mem: Some("64MB".to_owned()),
            max_parallel_maintenance_workers: Some("2".to_owned()),
        }
    }

    /// The operator-facing lines are a contract, including their two-space indent.
    ///
    /// `expect-test` trims the common indentation of a literal, so it cannot express a block
    /// whose every line starts with two spaces; the comparison is exact `assert_eq!` instead.
    #[test]
    fn migrate_prints_the_semantic_hnsw_outcome() {
        let render = |outcome| render_migrate(&hnsw_report(outcome));
        let maintenance = "  maintenance_work_mem: 64MB\n  max_parallel_maintenance_workers: 2\n";

        assert_eq!(
            render(SemanticHnswOutcome::IndexReady {
                index: "idx_bsl_search_serving_semantic_hnsw".to_owned(),
                dimension: 1024,
                build_elapsed: Duration::from_millis(12_340),
            }),
            format!(
                "  Semantic HNSW: index idx_bsl_search_serving_semantic_hnsw \
                 (dimension 1024, 12.3s)\n{maintenance}"
            )
        );
        assert_eq!(
            render(SemanticHnswOutcome::Off {
                dropped: true,
                index: "idx_bsl_search_serving_semantic_hnsw".to_owned(),
            }),
            format!(
                "  Semantic HNSW: off (index idx_bsl_search_serving_semantic_hnsw dropped)\n{maintenance}"
            )
        );
        assert_eq!(
            render(SemanticHnswOutcome::Off {
                dropped: false,
                index: "idx_bsl_search_serving_semantic_hnsw".to_owned(),
            }),
            format!("  Semantic HNSW: off (no managed index)\n{maintenance}")
        );
        assert_eq!(
            render(SemanticHnswOutcome::ExactOnlyNoIdentity),
            format!(
                "  Semantic HNSW: exact-only (embedding identity is not set; run admin migrate \
                 again after publish)\n{maintenance}"
            )
        );
        assert_eq!(
            render(SemanticHnswOutcome::ExactOnlyDimension { dimension: 4096 }),
            format!(
                "  Semantic HNSW: exact-only (dimension 4096 exceeds the HNSW limit 2000; \
                 managed index removed)\n{maintenance}"
            )
        );
        assert_eq!(
            render(SemanticHnswOutcome::SkippedNoVector),
            format!("  Semantic HNSW: skipped (vector extension is unavailable)\n{maintenance}")
        );
    }

    fn report() -> bsl_search::BaselineGcReport {
        bsl_search::BaselineGcReport {
            orphan_file_objects: 1,
            orphan_file_object_items: 2,
            orphan_semantic_embeddings: 3,
            orphan_content_objects: 4,
            deleted_file_objects: 5,
            deleted_file_object_items: 6,
            deleted_semantic_embeddings: 7,
            deleted_content_objects: 8,
        }
    }

    #[test]
    fn gc_reports_every_count_it_deleted() {
        expect_test::expect![[r#"
            Shared baseline garbage collection finished.
              Deleted file objects:       5
              Deleted file object items:  6
              Deleted semantic rows:      7
              Deleted content objects:    8
              Orphan file objects:        1
              Orphan file object items:   2
              Orphan semantic rows:       3
              Orphan content objects:     4
        "#]]
        .assert_eq(&render_gc(&report(), true));
    }

    #[test]
    fn a_gc_dry_run_reports_the_orphans_and_deletes_nothing() {
        expect_test::expect![[r#"
            Shared baseline garbage collection dry-run.
              Use --execute to apply deletions.
              Orphan file objects:        1
              Orphan file object items:   2
              Orphan semantic rows:       3
              Orphan content objects:     4
        "#]]
        .assert_eq(&render_gc(&report(), false));
    }
}
