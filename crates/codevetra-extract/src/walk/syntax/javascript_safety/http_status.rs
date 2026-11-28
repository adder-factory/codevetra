//! Literal response status positions in JavaScript-family syntax.

use super::{Scope, named_children, text_for};
use tree_sitter::Node;

pub(super) fn is_status_literal<'tree>(
    mut value: Node<'tree>,
    source: &str,
    scope: Option<&Scope<'tree, '_>>,
) -> bool {
    let raw = text_for(source, value);
    if raw.len() != 3 || !raw.parse::<u16>().is_ok_and(|n| (100..=599).contains(&n)) {
        return false;
    }
    while let Some(wrapper) = value
        .parent()
        .filter(|parent| parent.kind() == "parenthesized_expression")
    {
        value = wrapper;
    }
    let Some(parent) = value.parent() else {
        return false;
    };
    let field = |name| parent.child_by_field_name(name);
    match parent.kind() {
        "pair" => {
            field("value") == Some(value)
                && field("key").is_some_and(|key| {
                    matches!(key.kind(), "property_identifier" | "string")
                        && status_name(text_for(source, key).trim_matches(['\'', '"']))
                })
        }
        "assignment_expression" => {
            field("right") == Some(value)
                && field("left").is_some_and(|left| status_member(left, source))
        }
        "binary_expression" => {
            field("operator").is_some_and(|op| {
                matches!(
                    op.kind(),
                    "==" | "===" | "!=" | "!==" | "<" | "<=" | ">" | ">="
                )
            }) && [("left", "right"), ("right", "left")]
                .iter()
                .any(|(number, member)| {
                    field(number) == Some(value)
                        && field(member).is_some_and(|other| status_member(other, source))
                })
        }
        "arguments" => scope.is_some_and(|s| s.status_argument(parent, value)),
        _ => false,
    }
}

impl<'tree> Scope<'tree, '_> {
    fn status_argument(&self, arguments: Node<'tree>, value: Node<'tree>) -> bool {
        let Some(callee) = arguments
            .parent()
            .filter(|node| node.kind() == "call_expression")
            .and_then(|call| call.child_by_field_name("function"))
        else {
            return false;
        };
        let Some(position) = argument_position(arguments, value) else {
            return false;
        };
        let source = self.input.source;
        if callee.kind() == "member_expression" {
            let Some(object) = callee.child_by_field_name("object") else {
                return false;
            };
            let Some(receiver) = self.http_receiver(object) else {
                return false;
            };
            let Some(method) = callee.child_by_field_name("property") else {
                return false;
            };
            return receiver.accepts(text_for(source, method), position);
        }
        let Some(declaration) = self.unique_declaration(callee) else {
            return false;
        };
        let callable = match declaration.kind() {
            "function_declaration" => declaration,
            "variable_declarator"
                if declaration
                    .parent()
                    .and_then(|parent| parent.child_by_field_name("kind"))
                    .is_some_and(|kind| kind.kind() == "const") =>
            {
                let Some(value) = declaration.child_by_field_name("value").filter(|value| {
                    matches!(value.kind(), "arrow_function" | "function_expression")
                }) else {
                    return false;
                };
                value
            }
            _ => return false,
        };
        let Some(param) = callable
            .child_by_field_name("parameters")
            .and_then(|params| {
                named_children(params)
                    .filter(|p| p.kind() != "comment" && !is_this_parameter(*p, source))
                    .nth(position)
            })
            .or_else(|| {
                (position == 0)
                    .then(|| callable.child_by_field_name("parameter"))
                    .flatten()
            })
        else {
            return false;
        };
        let name = param
            .child_by_field_name("pattern")
            .or_else(|| param.child_by_field_name("left"))
            .unwrap_or(param);
        name.kind() == "identifier" && status_name(text_for(source, name))
    }
    fn http_receiver(&self, object: Node<'tree>) -> Option<HttpReceiver> {
        if object.kind() != "identifier" {
            return None;
        }
        let source = self.input.source;
        let name = text_for(source, object);
        if name == "Response" && self.binding(name, object).is_none() {
            return Some(HttpReceiver::Constructor);
        }
        if name == "NextResponse" && self.imported_from(name, object, "next/server") {
            return Some(HttpReceiver::Constructor);
        }
        let binding = self.unique_binding(object)?;
        if !super::is_callable_node(binding.declaration.kind()) {
            return None;
        }
        let parameter = binding.identifier.parent()?;
        if let Some(annotation) = parameter.child_by_field_name("type") {
            let ty = super::only_expression(annotation)?;
            let base = ty.child_by_field_name("name").unwrap_or(ty);
            return self.annotated_receiver(base);
        }
        match name {
            "res" | "response" => Some(HttpReceiver::Response),
            "c" | "ctx" | "context" => Some(HttpReceiver::Context),
            "reply" => Some(HttpReceiver::Reply),
            _ => None,
        }
    }
    fn annotated_receiver(&self, base: Node<'tree>) -> Option<HttpReceiver> {
        let name = text_for(self.input.source, base);
        if self.input.scopes?.has_local_type(base, name) {
            return None;
        }
        let Some(binding) = self.binding(name, base) else {
            return (name == "Response").then_some(HttpReceiver::Response);
        };
        if binding.declaration.kind() != "import_specifier" {
            return None;
        }
        let imported = binding.declaration.child_by_field_name("name")?;
        let from = |module| self.imported_from(name, base, module);
        match text_for(self.input.source, imported) {
            "Response"
                if from("express") || from("express-serve-static-core") || from("undici") =>
            {
                Some(HttpReceiver::Response)
            }
            "ServerResponse"
                if from("node:http") || from("http") || from("node:https") || from("https") =>
            {
                Some(HttpReceiver::Response)
            }
            "Context" if from("hono") => Some(HttpReceiver::Context),
            "FastifyReply" if from("fastify") => Some(HttpReceiver::Reply),
            _ => None,
        }
    }
}

fn argument_position(arguments: Node<'_>, value: Node<'_>) -> Option<usize> {
    // A preceding spread makes the parameter position unknown.
    named_children(arguments)
        .take(64)
        .filter(|arg| arg.kind() != "comment")
        .take_while(|arg| arg.kind() != "spread_element")
        .position(|arg| arg == value)
}

enum HttpReceiver {
    Response,
    Constructor,
    Context,
    Reply,
}

impl HttpReceiver {
    fn accepts(&self, method: &str, position: usize) -> bool {
        matches!(
            (self, method, position),
            (
                Self::Response,
                "status" | "sendStatus" | "writeHead" | "redirect",
                0
            ) | (Self::Reply, "code" | "status", 0)
                | (Self::Constructor | Self::Context, "redirect", 1)
                | (Self::Context, "json" | "text" | "body" | "html", 1)
        )
    }
}

fn is_this_parameter(node: Node<'_>, source: &str) -> bool {
    node.child_by_field_name("pattern")
        .is_some_and(|pattern| text_for(source, pattern) == "this")
}

fn status_name(name: &str) -> bool {
    matches!(name, "status" | "statusCode")
}

fn status_member(node: Node<'_>, source: &str) -> bool {
    node.kind() == "member_expression"
        && node
            .child_by_field_name("property")
            .is_some_and(|property| status_name(text_for(source, property)))
}
