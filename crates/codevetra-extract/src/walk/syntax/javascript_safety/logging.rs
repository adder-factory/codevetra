//! Recognize the one-expression serialization sink behind a logger.
use super::super::HealthWalkInput;
use super::{
    ExtractError, Scope, is_callable_node, member, only_expression, simple_const, text_for,
};
use tree_sitter::Node;

pub(in crate::walk) fn exported_sink(
    callable: Node<'_>,
    source: &str,
    language: codevetra_domain::SourceLanguage,
    scopes: Option<&crate::walk::javascript_scopes::ScopeIndex<'_>>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<bool, ExtractError> {
    if !matches!(
        callable.kind(),
        "function_declaration" | "function_expression" | "arrow_function"
    ) {
        return Ok(false);
    }
    let Some(body) = callable.child_by_field_name("body") else {
        return Ok(false);
    };
    let call = if body.kind() == "statement_block" {
        only_expression(body)
            .filter(|statement| statement.kind() == "expression_statement")
            .and_then(only_expression)
    } else {
        Some(body)
    };
    let Some(call) = call.filter(|call| call.kind() == "call_expression") else {
        return Ok(false);
    };
    let Some(function) = call.child_by_field_name("function") else {
        return Ok(false);
    };
    let input = HealthWalkInput {
        body,
        source,
        language,
        scopes,
        async_symbol: false,
    };
    let scope = match Scope::new(input, cancelled) {
        Err(ExtractError::OutputLimit) => return Ok(false),
        result => result?,
    };
    Ok(scope.adapter_event(call, function) == Some(callable))
}

impl<'tree> Scope<'tree, '_> {
    pub(super) fn level_logger_sink(&self, call: Node<'tree>, function: Node<'tree>) -> bool {
        self.adapter_event(call, function).is_some_and(|callable| {
            callable.kind() == "method_definition"
                && exported_logger_method(callable, self.input.source)
        })
    }
    /// An exported logging adapter emitting its one event parameter as a JSON
    /// line. Additional work, ad-hoc payloads and debug-level probes retain
    /// their ordinary evidence, including inside logging modules.
    fn adapter_event(&self, call: Node<'tree>, function: Node<'tree>) -> Option<Node<'tree>> {
        let source = self.input.source;
        if member(function, source) != Some(("console", "log"))
            || self.binding("JSON", call).is_some()
        {
            return None;
        }
        let argument = call
            .child_by_field_name("arguments")
            .and_then(only_expression)?;
        let serialized = if argument.kind() == "template_string" {
            let substitution =
                only_expression(argument).filter(|node| node.kind() == "template_substitution")?;
            only_expression(substitution)?
        } else {
            argument
        };
        if serialized.kind() != "call_expression"
            || serialized
                .child_by_field_name("function")
                .and_then(|method| member(method, source))
                != Some(("JSON", "stringify"))
        {
            return None;
        }
        let value = serialized
            .child_by_field_name("arguments")
            .and_then(only_expression)
            .filter(|value| value.kind() == "identifier")?;
        let binding = self.unique_binding(value)?;
        let callable = binding.declaration;
        if !is_callable_node(callable.kind())
            || !direct_event_parameter(callable, binding.identifier)
        {
            return None;
        }
        let body = callable.child_by_field_name("body");
        (body == Some(call)
            || body
                .and_then(only_expression)
                .filter(|statement| statement.kind() == "expression_statement")
                .and_then(only_expression)
                == Some(call))
        .then_some(callable)
    }
}

fn direct_event_parameter(callable: Node<'_>, identifier: Node<'_>) -> bool {
    let parameter = callable.child_by_field_name("parameter").or_else(|| {
        callable
            .child_by_field_name("parameters")
            .and_then(only_expression)
    });
    parameter.is_some_and(|param| {
        param == identifier || param.child_by_field_name("pattern") == Some(identifier)
    })
}

fn exported_logger_method(method: Node<'_>, source: &str) -> bool {
    let Some(name) = method.child_by_field_name("name") else {
        return false;
    };
    if !matches!(
        text_for(source, name),
        "log" | "debug" | "info" | "warn" | "error" | "trace"
    ) {
        return false;
    }
    let Some(owner) = method.parent().and_then(|body| body.parent()) else {
        return false;
    };
    if !owner
        .child_by_field_name("name")
        .is_some_and(|name| matches!(text_for(source, name), "logger" | "Logger"))
    {
        return false;
    }
    let exported = match owner.kind() {
        "variable_declarator" if simple_const(owner) => owner.parent(),
        "class_declaration" => Some(owner),
        _ => None,
    };
    exported
        .and_then(|decl| decl.parent())
        .is_some_and(|parent| parent.kind() == "export_statement")
}
