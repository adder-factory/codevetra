//! Continuation arguments are scoped to a native listener, even after a proxy re-pins.
use super::{
    ADMIN_TOOL, EXPLORE_TOOL, FIND_TOOL, GRAPH_TOOL, Map, SESSION_TOOL, ToolCall, ToolError,
    ToolErrorCode, ToolResult, Value, safe_error,
};
// Stamp opaque cursor and source tokens at issuance. The scope follows the
// request through nested dispatch and holds no history or source text.
tokio::task_local! {
    pub(crate) static ISSUER: NestedDispatch;
}

pub(super) fn issuer() -> Option<String> {
    ISSUER.try_with(|scope| scope.issuer.clone()).ok()
}

fn tag(instance: &str) -> String {
    blake3::hash(instance.as_bytes()).to_hex()[..32].to_owned()
}

pub(super) fn cursor(digest: &str) -> String {
    issuer().map_or_else(
        || format!("c_{digest}"),
        |owner| format!("c_{digest}_{owner}"),
    )
}

// A replacement can start counting at one again. Keep the first owner's IDs
// unchanged and reserve a disjoint, JSON-safe range for each subsequent owner.
const JOB_RANGE: u64 = 1 << 32;
const MAX_JOB_ID: u64 = (1 << 53) - 1;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Continuation {
    Job,
    Cursor,
    Source,
}

impl Continuation {
    fn conflict(self) -> ToolError {
        let message = match self {
            Self::Job => {
                "native project owner changed. The prior job outcome is unverified. Check codevetra_status before starting new work. Discard the old jobId. Cancel only with a current jobId from this session."
            }
            Self::Cursor => {
                "native project owner changed. The prior cursor is unverified. Repeat the query without since to obtain a fresh cursor."
            }
            Self::Source => {
                "native project owner changed. The prior source handle is unverified. Read by file path or request sourceReuse=full without knownSources."
            }
        };
        safe_error(ToolErrorCode::Conflict, message)
    }
}

struct Arguments<'a> {
    job: Option<u64>,
    cancel: bool,
    cursor: Option<&'a str>,
    handle: Option<&'a str>,
    known: &'a [Value],
}

impl<'a> Arguments<'a> {
    fn parse(tool: &str, arguments: &'a Map<String, Value>) -> Self {
        let text = |key: &str| arguments.get(key).and_then(Value::as_str);
        Self {
            job: arguments.get("jobId").and_then(Value::as_u64),
            cancel: tool == ADMIN_TOOL && text("action") == Some("cancel"),
            // changed_since and note accept timestamps, not delta cursors.
            cursor: match tool {
                FIND_TOOL | GRAPH_TOOL | EXPLORE_TOOL => text("since"),
                _ => None,
            },
            handle: text("sourceHandle"),
            known: match (text("sourceReuse"), arguments.get("knownSources")) {
                (Some("reuse"), Some(Value::Array(handles))) => handles,
                _ => &[],
            },
        }
    }

    fn kind(&self) -> Option<Continuation> {
        if self.job.is_some() || self.cancel {
            Some(Continuation::Job)
        } else if self.cursor.is_some() {
            Some(Continuation::Cursor)
        } else if self.handle.is_some() || !self.known.is_empty() {
            Some(Continuation::Source)
        } else {
            None
        }
    }
}

#[cfg(unix)]
pub(crate) fn owner_conflict(tool: &str, arguments: &Map<String, Value>) -> Option<ToolError> {
    Arguments::parse(tool, arguments)
        .kind()
        .map(Continuation::conflict)
}

pub(crate) struct Forwarding {
    pub(crate) expected_owner: Option<String>,
    pub(crate) macro_job_base: Option<u64>,
}

impl Forwarding {
    pub(crate) const fn direct(expected_owner: Option<String>) -> Self {
        Self {
            expected_owner,
            macro_job_base: None,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Session {
    pub(crate) instance: Option<String>,
    job_base: u64,
}

// A macro may hold continuations in saved arguments or positional values.
// Check each concrete step only once, after project routing and substitution.
pub(crate) struct NestedDispatch {
    issuer: String,
    session: Session,
    changed: bool,
}

impl NestedDispatch {
    #[cfg(unix)]
    pub(crate) fn new(instance: &str, changed: bool, base: Option<u64>) -> Result<Self, ToolError> {
        let mut job_base = base.unwrap_or_default();
        if !job_base.is_multiple_of(JOB_RANGE) || job_base > MAX_JOB_ID {
            return Err(ToolError::internal());
        }
        if changed {
            job_base = next_base(job_base)?;
        }
        Ok(Self {
            issuer: tag(instance),
            session: Session {
                instance: Some(instance.to_owned()),
                job_base,
            },
            changed,
        })
    }
}

pub(super) fn prepare_step(call: &mut ToolCall) -> Result<u64, ToolError> {
    ISSUER
        .try_with(|scope| {
            if scope.changed
                && let Some(kind) = Arguments::parse(&call.name, &call.arguments).kind()
            {
                return Err(kind.conflict());
            }
            scope.session.prepare(call)?;
            Ok(scope.session.job_base)
        })
        .unwrap_or(Ok(0))
}

fn next_base(base: u64) -> Result<u64, ToolError> {
    base.checked_add(JOB_RANGE)
        .filter(|next| *next <= MAX_JOB_ID)
        .ok_or_else(ToolError::internal)
}

impl Session {
    pub(crate) fn forwarding(&self, call: &mut ToolCall) -> Result<Forwarding, ToolError> {
        if call.name == SESSION_TOOL
            && call.arguments.get("action").and_then(Value::as_str) == Some("macro_run")
        {
            return Ok(Forwarding {
                expected_owner: self.instance.clone(),
                macro_job_base: (self.job_base != 0).then_some(self.job_base),
            });
        }
        Ok(Forwarding::direct(self.prepare(call)?))
    }

    pub(crate) fn prepare(&self, call: &mut ToolCall) -> Result<Option<String>, ToolError> {
        let args = Arguments::parse(&call.name, &call.arguments);
        if args.kind().is_none() {
            return Ok(None);
        }
        if self.job_base != 0 {
            if args.cancel && args.job.is_none() {
                return Err(Continuation::Job.conflict());
            }
            let owner = tag(self.instance.as_deref().ok_or_else(ToolError::internal)?);
            if args.cursor.is_some_and(|id| !id.ends_with(&owner)) {
                return Err(Continuation::Cursor.conflict());
            }
            if args
                .handle
                .into_iter()
                .chain(args.known.iter().filter_map(Value::as_str))
                .any(|token| !super::source_reuse::issued_by(token, &owner))
            {
                return Err(Continuation::Source.conflict());
            }
            if let Some(job) = args.job {
                let id = job
                    .checked_sub(self.job_base)
                    .filter(|id| (1..JOB_RANGE).contains(id))
                    .ok_or_else(|| Continuation::Job.conflict())?;
                call.arguments.insert("jobId".to_owned(), Value::from(id));
            }
        }
        Ok(self.instance.clone())
    }

    pub(crate) fn observe(
        &mut self,
        prior: Option<&str>,
        instance: String,
    ) -> Result<u64, ToolError> {
        if self.instance.as_deref() != Some(&instance) {
            // A delayed reply from an older connection must not rotate the pin back.
            if self.instance.as_deref() != prior {
                return Err(safe_error(
                    ToolErrorCode::Unavailable,
                    "native owner changed during the call. Its outcome is unverified. Check codevetra_status.",
                ));
            }
            if prior.is_some() {
                self.job_base = next_base(self.job_base)?;
            }
            self.instance = Some(instance);
        }
        Ok(self.job_base)
    }
}

pub(crate) fn present(
    mut result: ToolResult,
    base: u64,
    changed: bool,
) -> Result<ToolResult, ToolError> {
    if let Some(fields) = result.structured_content_mut()
        && let Some(job) = fields.get_mut("jobId")
    {
        let id = job
            .as_u64()
            .filter(|id| (1..JOB_RANGE).contains(id))
            .ok_or_else(ToolError::internal)?;
        if base != 0 {
            *job = Value::from(base.checked_add(id).ok_or_else(ToolError::internal)?);
            result = super::json_result(fields)?.with_additional_text_from(&result);
        }
    }
    if changed {
        return super::source_reuse::owner_changed(result);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn timestamps_and_full_source_reads_do_not_continue_the_old_owner()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut session = Session::default();
        session.observe(None, "first".to_owned())?;
        for (name, fields, pinned) in [
            (
                super::super::CHANGED_SINCE_TOOL,
                json!({"since":"2026-01-01"}),
                false,
            ),
            (super::super::NOTE_TOOL, json!({"since":1}), false),
            (FIND_TOOL, json!({"since":"c_previous"}), true),
            (GRAPH_TOOL, json!({"since":"c_previous"}), true),
            (EXPLORE_TOOL, json!({"since":"c_previous"}), true),
            (
                super::super::FILES_TOOL,
                json!({"sourceReuse":"reuse","knownSources":["previous"]}),
                true,
            ),
            (
                super::super::FILES_TOOL,
                json!({"sourceReuse":"reset","knownSources":["previous"]}),
                false,
            ),
        ] {
            let mut call = ToolCall {
                name: name.to_owned(),
                arguments: serde_json::from_value(fields)?,
            };
            assert_eq!(
                session.prepare(&mut call)?.as_deref(),
                pinned.then_some("first")
            );
        }
        Ok(())
    }

    #[test]
    fn delayed_replies_cannot_repin_a_retired_owner() -> Result<(), ToolError> {
        let mut session = Session::default();
        session.observe(None, "first".to_owned())?;
        let base = session.observe(Some("first"), "second".to_owned())?;
        assert_eq!(session.observe(Some("first"), "second".to_owned())?, base);
        assert!(session.observe(Some("first"), "first".to_owned()).is_err());
        assert_eq!(session.instance.as_deref(), Some("second"));
        Ok(())
    }
}
