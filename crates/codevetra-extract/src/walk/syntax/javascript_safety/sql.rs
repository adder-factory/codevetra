//! Bounded proof of string-literal operands. Named imports retain their source
//! offsets until project resolution can inspect the exact export.
use super::super::{HealthWalkInput, children, is_javascript_language};
use super::{
    ExtractError, Metric, Scope, SymbolHealthMetrics, add, named_children, only_expression,
    simple_const, span_for,
};
use tree_sitter::Node;

const MAX_STRING_PROOF_NODES: usize = 128;

struct StringProof {
    remaining: usize,
    imports: Vec<u64>,
}

impl Default for StringProof {
    fn default() -> Self {
        Self {
            remaining: MAX_STRING_PROOF_NODES,
            imports: Vec::new(),
        }
    }
}

pub(in crate::walk) fn constant_export(
    declaration: Node<'_>,
    source: &str,
    language: codevetra_domain::SourceLanguage,
    scopes: Option<&crate::walk::javascript_scopes::ScopeIndex<'_>>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<bool, ExtractError> {
    if !is_javascript_language(language) || !simple_const(declaration) {
        return Ok(false);
    }
    let Some(value) = declaration.child_by_field_name("value") else {
        return Ok(false);
    };
    if value.has_error() {
        return Ok(false);
    }
    match value.kind() {
        "string" => return Ok(true),
        "template_string"
            if !named_children(value).any(|child| child.kind() == "template_substitution") =>
        {
            return Ok(true);
        }
        "template_string" | "binary_expression" | "parenthesized_expression" | "identifier" => {}
        _ => return Ok(false),
    }
    let input = HealthWalkInput {
        body: value,
        language,
        async_symbol: false,
        source,
        scopes,
    };
    let scope = match Scope::new(input, cancelled) {
        Err(ExtractError::OutputLimit) => return Ok(false),
        result => result?,
    };
    let mut proof = StringProof::default();
    Ok(scope.constant_string(value, &mut proof) && proof.imports.is_empty())
}

impl<'tree> Scope<'tree, '_> {
    pub(super) fn record_sql(
        &self,
        metrics: &mut SymbolHealthMetrics,
        node: Node<'tree>,
    ) -> Result<(), ExtractError> {
        let mut proof = StringProof::default();
        let constant = self.constant_string(node, &mut proof);
        if !constant || !proof.imports.is_empty() {
            add(metrics, Metric::SqlStringConcatenation, node)?;
            if constant {
                metrics
                    .operation_sites
                    .record_sql_imports(span_for(node)?, proof.imports);
            } else {
                metrics
                    .operation_sites
                    .prefer_runtime_sql_sample(span_for(node)?);
            }
        }
        Ok(())
    }
    /// Bound the entire proof, including repeated references and cycles.
    /// Unproved expressions continue to produce an operation site.
    fn constant_string(&self, node: Node<'tree>, proof: &mut StringProof) -> bool {
        let Some(next) = proof.remaining.checked_sub(1) else {
            return false;
        };
        proof.remaining = next;
        if node.has_error() || node.is_missing() {
            return false;
        }
        match node.kind() {
            "string" => true,
            "template_string" => named_children(node).all(|child| match child.kind() {
                "string_fragment" | "escape_sequence" => true,
                "template_substitution" => {
                    only_expression(child).is_some_and(|value| self.constant_string(value, proof))
                }
                _ => false,
            }),
            "binary_expression"
                if node
                    .child_by_field_name("operator")
                    .is_some_and(|op| op.kind() == "+") =>
            {
                ["left", "right"].iter().all(|field| {
                    node.child_by_field_name(field)
                        .is_some_and(|operand| self.constant_string(operand, proof))
                })
            }
            "parenthesized_expression" => {
                only_expression(node).is_some_and(|inner| self.constant_string(inner, proof))
            }
            "identifier" => self.constant_binding(node, proof),
            _ => false,
        }
    }

    fn constant_binding(&self, node: Node<'tree>, proof: &mut StringProof) -> bool {
        let Some(binding) = self.unique_binding(node) else {
            return false;
        };
        let declaration = binding.declaration;
        if declaration.kind() == "import_specifier" {
            let Some(offset) = named_value_import_offset(declaration) else {
                return false;
            };
            proof.imports.push(offset);
            return true;
        }
        simple_const(declaration)
            && declaration.child_by_field_name("name") == Some(binding.identifier)
            && declaration
                .child_by_field_name("value")
                .is_some_and(|value| self.constant_string(value, proof))
    }
}

fn named_value_import_offset(specifier: Node<'_>) -> Option<u64> {
    let name = specifier.child_by_field_name("name")?;
    let mut current = Some(specifier);
    while let Some(node) = current {
        if node.child(0).is_some_and(|first| first.kind() == "type") {
            return None;
        }
        if node.kind() == "import_statement" {
            return (!children(node).any(|child| child.kind() == "type"))
                .then(|| u64::try_from(name.start_byte()).ok())
                .flatten();
        }
        current = node.parent();
    }
    None
}
