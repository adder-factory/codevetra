//! The structured facts a client that reads only text still needs.
//!
//! A tool can show its answer as prose and keep positions, cursors, counts and
//! freshness in the structured result. Revisions without structured results
//! get those facts as a short JSON text block instead.

use serde_json::{Map, Value};

/// The block's size. What does not fit is left out, the deepest facts first.
const MAXIMUM_BYTES: usize = 4_096;
/// Longer strings are source or prose, which the answer's own text holds.
const MAXIMUM_STRING_BYTES: usize = 256;
/// Levels of nested objects that are followed.
const MAXIMUM_DEPTH: usize = 4;
/// Quotes, colon and comma around a field, or a nested object's braces too.
const FIELD_BYTES: usize = 6;

/// Every short scalar of `structured`, in its original place. Lists are left
/// out, because the text lists what they hold.
pub(crate) fn facts(structured: &Map<String, Value>) -> Map<String, Value> {
    let mut remaining = MAXIMUM_BYTES;
    short_fields(structured, MAXIMUM_DEPTH, &mut remaining)
}

fn short_fields(
    object: &Map<String, Value>,
    depth: usize,
    remaining: &mut usize,
) -> Map<String, Value> {
    let mut kept = Map::new();
    // An object's own facts come before those nested in it, so a large nested
    // object cannot push out the freshness beside it.
    for (name, value) in object {
        if is_short(value) && take(remaining, name.len() + value.to_string().len()) {
            kept.insert(name.clone(), value.clone());
        }
    }
    let Some(depth) = depth.checked_sub(1) else {
        return kept;
    };
    for (name, value) in object {
        let Value::Object(nested) = value else {
            continue;
        };
        if !take(remaining, name.len()) {
            continue;
        }
        let nested = short_fields(nested, depth, remaining);
        if !nested.is_empty() {
            kept.insert(name.clone(), Value::Object(nested));
        }
    }
    kept
}

fn is_short(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => true,
        Value::String(text) => text.len() <= MAXIMUM_STRING_BYTES,
        Value::Array(_) | Value::Object(_) => false,
    }
}

/// Charge one field, or refuse it when it no longer fits.
fn take(remaining: &mut usize, bytes: usize) -> bool {
    remaining
        .checked_sub(bytes.saturating_add(FIELD_BYTES))
        .map(|left| *remaining = left)
        .is_some()
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value, json};

    use super::{MAXIMUM_BYTES, MAXIMUM_STRING_BYTES, facts};

    fn object(value: Value) -> Map<String, Value> {
        let Value::Object(object) = value else {
            panic!("the fixture is not an object");
        };
        object
    }

    #[test]
    fn positions_cursors_and_freshness_stay_while_lists_and_long_text_go() {
        let structured = object(json!({
            "freshness": "current",
            "rows": [{"id": 1}],
            "evidence": {
                "excerpt": {"endByte": 65_536, "text": "x".repeat(MAXIMUM_STRING_BYTES + 1)},
                "cursor": {"callId": "c-1", "hasMore": true},
                "empty": {"rows": []},
                "stale": null,
            },
        }));
        assert_eq!(
            Value::Object(facts(&structured)),
            json!({
                "freshness": "current",
                "evidence": {
                    "excerpt": {"endByte": 65_536},
                    "cursor": {"callId": "c-1", "hasMore": true},
                    "stale": null,
                },
            })
        );
    }

    #[test]
    fn the_block_is_bounded_and_keeps_the_outer_facts() {
        let crowded = (0..2_000)
            .map(|index| (format!("field{index}"), json!({"value": "x".repeat(200)})))
            .chain([("freshness".to_owned(), json!("stale"))])
            .collect::<Map<_, _>>();
        let kept = facts(&crowded);
        assert_eq!(kept["freshness"], "stale");
        assert!(kept.len() > 1);
        assert!(Value::Object(kept).to_string().len() <= MAXIMUM_BYTES);

        let mut deep = json!({"endByte": 1});
        for _ in 0..50 {
            deep = json!({"inner": deep});
        }
        assert_eq!(Value::Object(facts(&object(deep))), json!({}));
    }
}
