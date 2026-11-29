//! Quarantine source-derived field failures before any dependent edges or search
//! documents are built. Storage still performs full canonical validation.

use std::collections::BTreeMap;

use codevetra_db::{CanonicalField, SkippedIndexItems};
use codevetra_domain::{
    FileParseStatus, SourceSpan, SymbolId, SymbolKind, symbol_signature_is_search_safe,
};
use codevetra_extract::{ExtractedFile, ExtractedSymbol};

fn rejected_symbol(symbol: &ExtractedSymbol) -> Option<(CanonicalField, &str)> {
    if CanonicalField::QualifiedName.rejects(&symbol.qualified_name) {
        return Some((CanonicalField::QualifiedName, &symbol.qualified_name));
    }
    let signature = symbol.signature.as_deref()?;
    CanonicalField::Signature
        .rejects(signature)
        .then_some((CanonicalField::Signature, signature))
}

pub(super) fn quarantine(file: &mut ExtractedFile, skipped: &mut SkippedIndexItems) {
    let before = skipped.count();
    record_sql_concatenations(file, skipped);
    let removed = quarantine_symbols(file, skipped);
    quarantine_references(file, skipped, &removed);
    if !removed.is_empty() {
        remove_dependent_facts(file, &removed);
    }
    if before != skipped.count() && file.parse_status == FileParseStatus::Parsed {
        file.parse_status = FileParseStatus::Partial;
    }
}

/// Record each unproven SQL concatenation against its innermost enclosing symbol.
fn record_sql_concatenations(file: &ExtractedFile, skipped: &mut SkippedIndexItems) {
    for diagnostic in &file.diagnostics {
        if diagnostic.code == codevetra_extract::DiagnosticCode::UnprovenSqlConcatenation
            && let Some(span) = diagnostic.span
        {
            let kind = if skipped.samples_full() {
                SymbolKind::File
            } else {
                innermost_symbol_kind(&file.symbols, span)
            };
            skipped.record(
                &file.path,
                span,
                kind,
                CanonicalField::SqlConcatenation,
                "concat",
            );
        }
    }
}

fn innermost_symbol_kind(symbols: &[ExtractedSymbol], span: SourceSpan) -> SymbolKind {
    symbols
        .iter()
        .filter(|s| {
            s.span.start_byte() <= span.start_byte() && s.span.end_byte() >= span.end_byte()
        })
        .min_by_key(|s| s.span.end_byte() - s.span.start_byte())
        .map_or(SymbolKind::File, |s| s.kind)
}

/// Remove symbols with a rejected source-derived field and return their kinds.
fn quarantine_symbols(
    file: &mut ExtractedFile,
    skipped: &mut SkippedIndexItems,
) -> BTreeMap<SymbolId, SymbolKind> {
    let mut removed = BTreeMap::new();
    file.symbols.retain(|symbol| {
        if let Some((field, value)) = rejected_symbol(symbol) {
            skipped.record(&file.path, symbol.span, symbol.kind, field, value);
            // Normalization already omits this signature from the declaration
            // and search document. Its owner and dependent facts remain valid.
            if field == CanonicalField::Signature
                && !symbol_signature_is_search_safe(symbol.kind, value)
            {
                return true;
            }
            removed.insert(symbol.id.clone(), symbol.kind);
            false
        } else {
            true
        }
    });
    removed
}

/// Remove rejected reference names and every reference owned by a removed symbol.
fn quarantine_references(
    file: &mut ExtractedFile,
    skipped: &mut SkippedIndexItems,
    removed: &BTreeMap<SymbolId, SymbolKind>,
) {
    file.references.retain(|reference| {
        let rejected_owner = reference
            .owner
            .as_ref()
            .and_then(|id| removed.get(id))
            .copied();
        if CanonicalField::ReferenceName.rejects(&reference.name) {
            let kind = rejected_owner.or_else(|| {
                reference
                    .owner
                    .as_ref()
                    .filter(|_| !skipped.samples_full())
                    .and_then(|id| file.symbols.iter().find(|s| &s.id == id))
                    .map(|s| s.kind)
            });
            skipped.record(
                &file.path,
                reference.span,
                kind.unwrap_or(SymbolKind::File),
                CanonicalField::ReferenceName,
                &reference.name,
            );
            return false;
        }
        // The declaration's diagnostic accounts for its dependent facts.
        rejected_owner.is_none()
    });
}

fn remove_dependent_facts(file: &mut ExtractedFile, removed: &BTreeMap<SymbolId, SymbolKind>) {
    file.containments
        .retain(|edge| !removed.contains_key(&edge.parent) && !removed.contains_key(&edge.child));
    file.call_scope_sites
        .retain(|site| !removed.contains_key(&site.owner));
    file.numerical_sites.retain(|site| {
        site.owner
            .as_ref()
            .is_none_or(|id| !removed.contains_key(id))
    });
}

/// Hash each sampled source once with a fixed streaming buffer after canonical validation.
pub(super) fn source_columns(
    root: &codevetra_extract::SourceRoot,
    file: &codevetra_db::FileInput,
    offsets: &[u64],
    cancellation: &crate::StageCancellation,
) -> Result<Vec<u32>, codevetra_db::GenerationValidationError> {
    use codevetra_db::{GenerationValidationError, StorageError};
    let invalid = || {
        GenerationValidationError::Storage(StorageError::InvalidInput {
            field: "diagnostic_source",
        })
    };
    let path =
        codevetra_domain::NormalizedPath::parse(&file.normalized_path).map_err(|_| invalid())?;
    let limits = super::exact_limit_ceiling(file.byte_size).map_err(|_| invalid())?;
    root.verified_source_columns(
        &path,
        &file.content_hash,
        offsets,
        codevetra_extract::SourceReadOptions::new(limits, || cancellation.is_cancelled()),
    )
    .map_err(|_| {
        if cancellation.is_cancelled() {
            GenerationValidationError::Cancelled
        } else {
            invalid()
        }
    })
}
