//! Read-only historical biomarkers. No current symbol, layer or detector
//! lookup may contribute evidence to a previous run.
use super::{
    BiomarkerMode, BiomarkerPresentation, INSIGHT_MAXIMUM_LIMIT, IndexFreshness,
    RankedBiomarkerFilters, StructuralFinding, StructuralFindingQuery, StructuralFindingSeverity,
    StructuralFindingStats, ToolError, ToolResult, biomarker_result, finding_text, internal_error,
    optional_text, render_coverage_biomarker_markdown, render_ranked_biomarker_markdown,
    render_stats_biomarker_markdown, requested_biomarker_symbols,
};
use codevetra_db::SupersededFindings;
use serde_json::{Map, Value, json};

pub(super) struct Selection<'a> {
    mode: BiomarkerMode,
    arguments: &'a Map<String, Value>,
    pub(super) query: Option<StructuralFindingQuery>,
    pub(super) names: Vec<String>,
}

impl<'a> Selection<'a> {
    pub(super) fn parse(
        mode: BiomarkerMode,
        arguments: &'a Map<String, Value>,
    ) -> Result<Self, ToolError> {
        let mut names = Vec::new();
        let query = match mode {
            BiomarkerMode::Ranked => Some(RankedBiomarkerFilters::parse(arguments)?.query()?),
            BiomarkerMode::Symbol => {
                names = requested_biomarker_symbols(arguments)?.1;
                Some(
                    StructuralFindingQuery::new(INSIGHT_MAXIMUM_LIMIT)
                        .map_err(internal_error)?
                        .with_minimum_severity(StructuralFindingSeverity::Info),
                )
            }
            BiomarkerMode::Coverage | BiomarkerMode::Stats => None,
        };
        Ok(Self {
            mode,
            arguments,
            query,
            names,
        })
    }

    pub(super) fn historical_result(
        &self,
        origin: &SupersededFindings,
        totals: &StructuralFindingStats,
        rows: &[StructuralFinding],
        matched: u64,
        presentation: BiomarkerPresentation<'_>,
    ) -> Result<ToolResult, ToolError> {
        let mut evidence = match self.mode {
            BiomarkerMode::Stats => json!({"stats":stats(totals, origin)?}),
            BiomarkerMode::Coverage => {
                let detector = optional_text(self.arguments, "biomarker")?;
                let population = totals
                    .detector_coverage()
                    .iter()
                    .filter(|item| detector.is_none_or(|name| name == item.detector))
                    .collect::<Vec<_>>();
                json!({"nativeSymbolPopulation":population})
            }
            BiomarkerMode::Ranked | BiomarkerMode::Symbol => {
                let filters = if self.mode == BiomarkerMode::Ranked {
                    RankedBiomarkerFilters::parse(self.arguments)?.evidence()
                } else {
                    // Only finding rows survive graph pruning. Names select
                    // historical owners, without asserting a unique live match.
                    json!({"symbols": self.names, "match":"stored_finding_names","minSeverity":"info"})
                };
                let shown = u64::try_from(rows.len()).map_err(internal_error)?;
                json!({"findings":rows,"shown":shown,"total":matched,
                    "notShown":matched.saturating_sub(shown),"filters":filters})
            }
        };
        evidence["mode"] = json!(self.mode.as_str());
        label(&mut evidence, origin)?;
        biomarker_result(IndexFreshness::Stale, &evidence, presentation)
    }
}

pub(super) fn stats(
    totals: &StructuralFindingStats,
    origin: &SupersededFindings,
) -> Result<Value, ToolError> {
    let mut value = serde_json::to_value(totals).map_err(internal_error)?;
    label(&mut value, origin)?;
    Ok(value)
}

fn label(value: &mut Value, origin: &SupersededFindings) -> Result<(), ToolError> {
    let fields = value.as_object_mut().ok_or_else(ToolError::internal)?;
    let provenance = serde_json::to_value(origin).map_err(internal_error)?;
    fields.extend(
        provenance
            .as_object()
            .ok_or_else(ToolError::internal)?
            .clone(),
    );
    fields.insert("state".to_owned(), json!("stale"));
    fields.insert("stale".to_owned(), json!(true));
    fields.insert("currentGenerationFenced".to_owned(), json!(false));
    fields.insert(
        "projectLayerAnalysis".to_owned(),
        json!({"state":"not_included"}),
    );
    fields.insert(
        "nextAction".to_owned(),
        json!("Run codevetra admin biomarkers-refresh --no-dry-run --confirm"),
    );
    Ok(())
}

pub(super) fn markdown(evidence: &Value, low_tokens: bool) -> String {
    let generation = finding_text(evidence, "generationId");
    let current = finding_text(evidence, "currentGenerationId");
    let reason = finding_text(evidence, "reason");
    let files = &evidence["changedFiles"];
    let truncated = if evidence["changedFilesTruncated"] == true {
        " (partial)"
    } else {
        ""
    };
    let report = match evidence["mode"].as_str() {
        Some("stats") => render_stats_biomarker_markdown(evidence, low_tokens),
        Some("coverage") => render_coverage_biomarker_markdown(evidence),
        _ if evidence["total"] == 0 => "No matching historical findings.".to_owned(),
        _ => render_ranked_biomarker_markdown(evidence, low_tokens),
    };
    format!(
        "STALE biomarkers from {generation} (current {current}, {reason})\nChanged files{truncated} {files}\n{report}"
    )
}
