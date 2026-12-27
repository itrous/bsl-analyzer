use anyhow::Result;
use ide::Location as IdeLocation;
use line_index::LineIndex;
use lsp_types::Location;
use rustc_hash::FxHashMap;
use vfs::FileId;

use crate::frozen_context::LatencyRequestContext;

pub(super) struct ReferenceLocationConverter<'ctx> {
    ctx: &'ctx LatencyRequestContext,
    /// The requested open document's identity and text, already in hand and not worth
    /// re-reading. Keeping its exact URI avoids losing source attribution when multiple open
    /// aliases share `FileId`. Absent for a request with no open source document — a
    /// workspace-wide search or a closed call-hierarchy anchor resolves targets cleanly.
    source: Option<(FileId, lsp_types::Url, String)>,
    target_files: FxHashMap<FileId, ReferenceTargetFile>,
}

pub(super) struct ReferenceTargetFile {
    pub(super) uri: lsp_types::Url,
    pub(super) text: String,
    line_index: LineIndex,
    pub(super) is_open: bool,
}

impl<'ctx> ReferenceLocationConverter<'ctx> {
    pub(super) fn new(
        ctx: &'ctx LatencyRequestContext,
        source_file_id: FileId,
        source_uri: lsp_types::Url,
        source_text: &str,
    ) -> Self {
        Self {
            ctx,
            source: Some((source_file_id, source_uri, source_text.to_string())),
            target_files: FxHashMap::default(),
        }
    }

    /// A converter for a request with no open source document of its own: every file it
    /// touches is read through the overlay-or-disk path like any other target.
    pub(super) fn detached(ctx: &'ctx LatencyRequestContext) -> Self {
        Self { ctx, source: None, target_files: FxHashMap::default() }
    }

    pub(super) fn convert(&mut self, ide_loc: IdeLocation) -> Result<Location> {
        let encoding = self.ctx.position_encoding;
        let target = self.target_file(ide_loc.file_id)?;
        let range = if target.is_open {
            crate::lsp::range_with_encoding(
                &target.line_index,
                &target.text,
                ide_loc.range,
                encoding,
            )
        } else {
            crate::lsp::disk_range_with_encoding(
                &target.line_index,
                &target.text,
                ide_loc.range,
                encoding,
            )
        }
        .ok_or_else(|| anyhow::anyhow!("Failed to convert reference range"))?;
        Ok(Location { uri: target.uri.clone(), range })
    }

    pub(super) fn target_file(&mut self, file_id: FileId) -> Result<&ReferenceTargetFile> {
        if !self.target_files.contains_key(&file_id) {
            let preferred = self
                .source
                .as_ref()
                .filter(|(source_id, _, _)| *source_id == file_id)
                .map(|(_, uri, text)| (uri, text.as_str()));
            let (uri, text, is_open) = resolve_target_buffer(self.ctx, file_id, preferred)?;
            let line_index = LineIndex::new(&text);
            self.target_files
                .insert(file_id, ReferenceTargetFile { uri, text, line_index, is_open });
        }

        Ok(self
            .target_files
            .get(&file_id)
            .expect("reference target file must be cached after insertion"))
    }
}

/// Resolve `(uri, text, is_open)` for projecting ranges computed against
/// `ctx.analysis.file_text(file_id)`.
///
/// An open client buffer is bound only when its text equals what analysis actually parsed,
/// so a stale URI alias never receives ranges or a document version derived from another
/// alias's text.
fn resolve_target_buffer(
    ctx: &LatencyRequestContext,
    file_id: FileId,
    preferred: Option<(&lsp_types::Url, &str)>,
) -> Result<(lsp_types::Url, String, bool)> {
    let analysis_text = ctx.analysis.file_text_arc(file_id);
    let analysis_str = analysis_text.as_ref();
    if let Some((uri, text)) = preferred {
        if text == analysis_str {
            return Ok((uri.clone(), text.to_string(), true));
        }
    }
    let uri = ctx.url_for_file_id(file_id)?;
    let uri_open_doc = ctx.mem_docs.get(&uri);
    if let Some(doc) = uri_open_doc {
        if doc.text() == analysis_str {
            return Ok((uri, doc.text().to_string(), true));
        }
    }
    // When multiple open aliases diverged, find the unique open buffer whose text matches
    // `analysis_str` rather than re-binding a rejected stale URI.
    let mut matching_open = ctx.mem_docs.iter().filter(|(open_uri, doc)| {
        doc.text().len() == analysis_str.len()
            && doc.text() == analysis_str
            && ctx.file_id_for_url(open_uri).ok() == Some(file_id)
    });
    if let (Some((open_uri, doc)), None) = (matching_open.next(), matching_open.next()) {
        return Ok((open_uri.clone(), doc.text().to_string(), true));
    }
    // Never fall back to disk coordinates on a URI that is currently open with different text.
    if uri_open_doc.is_some() {
        anyhow::bail!("open document {uri} does not match analyzed text for file {}", file_id.0);
    }
    Ok((uri, analysis_str.to_string(), false))
}
