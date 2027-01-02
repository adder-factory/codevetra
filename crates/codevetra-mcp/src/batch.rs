//! One bounded line for the answers to a JSON-RPC batch.
//!
//! An open batch holds one of the connection's batch slots until the writer has
//! written its line, and its answers together never outgrow one output line.
//! A client that stops reading therefore stops new batches from running, and
//! the memory its unread answers hold has a fixed bound.

use std::{io::Write as _, sync::Arc};

use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use crate::{
    protocol::{JsonRpcResponse, Outbound, RequestId},
    transport::Frame,
};

/// Admission for the batches one connection has open.
#[derive(Clone)]
pub(crate) struct BatchSlots(Arc<Semaphore>);

/// An admitted batch. Dropping it lets the connection open another one.
pub(crate) struct BatchSlot(OwnedSemaphorePermit);

impl BatchSlots {
    pub(crate) fn new(maximum_open: usize) -> Self {
        Self(Arc::new(Semaphore::new(maximum_open)))
    }

    /// `None` while the connection's earlier batches are unfinished or unread.
    pub(crate) fn admit(&self) -> Option<BatchSlot> {
        self.0.clone().try_acquire_owned().ok().map(BatchSlot)
    }
}

/// An encoded batch answer, and the slot it holds until it is written.
pub(crate) struct BatchLine {
    pub(crate) bytes: Vec<u8>,
    slot: Option<BatchSlot>,
}

impl BatchLine {
    /// Release the slot once the line has left the process.
    pub(crate) fn written(self) {
        drop(self.slot.map(|BatchSlot(permit)| permit));
    }
}

/// Answers encoded as they arrive, so no response value outlives its turn.
pub(crate) struct BatchAnswers {
    /// The line without its closing bracket, or `None` once an answer did not fit.
    line: Option<Frame>,
    ids: Vec<Option<RequestId>>,
    maximum_bytes: usize,
}

impl BatchAnswers {
    pub(crate) const fn new(maximum_bytes: usize) -> Self {
        Self {
            line: Some(Frame::new(maximum_bytes)),
            ids: Vec::new(),
            maximum_bytes,
        }
    }

    /// Keep one answer. The first one past the line's bound releases them all;
    /// the batch is then answered with one short error per request.
    pub(crate) fn push(&mut self, answer: JsonRpcResponse) {
        self.line = self
            .line
            .take()
            .and_then(|line| append(line, &answer, self.maximum_bytes));
        self.ids.push(answer.into_id());
    }

    /// The finished line, or `None` when nothing in the batch asked for an answer.
    pub(crate) fn finish(self, slot: Option<BatchSlot>) -> Option<Outbound> {
        if self.ids.is_empty() {
            return None;
        }
        let maximum_bytes = self.maximum_bytes;
        Some(match self.close() {
            Ok(bytes) => Outbound::Batch(BatchLine { bytes, slot }),
            Err(ids) => too_large(ids, maximum_bytes, slot),
        })
    }

    /// The whole array, or the requests to refuse when it could not be held.
    fn close(self) -> Result<Vec<u8>, Vec<Option<RequestId>>> {
        let Some(mut line) = self.line else {
            return Err(self.ids);
        };
        match line.write_all(b"]") {
            Ok(()) => Ok(line.bytes),
            Err(_) => Err(self.ids),
        }
    }
}

/// `line` with one more answer, while the closing bracket still fits after it.
/// An answer there is no memory for is refused like an oversized one.
fn append(mut line: Frame, answer: &JsonRpcResponse, maximum_bytes: usize) -> Option<Frame> {
    let separator: &[u8] = if line.bytes.is_empty() { b"[" } else { b"," };
    line.write_all(separator).ok()?;
    serde_json::to_writer(&mut line, answer).ok()?;
    (line.bytes.len() < maximum_bytes).then_some(line)
}

/// One error per request, or a single one when even those do not fit.
fn too_large(
    ids: Vec<Option<RequestId>>,
    maximum_bytes: usize,
    slot: Option<BatchSlot>,
) -> Outbound {
    let mut errors = BatchAnswers::new(maximum_bytes);
    for id in ids {
        errors.push(JsonRpcResponse::too_large(id));
    }
    errors.close().map_or_else(
        |_| Outbound::Response(JsonRpcResponse::too_large(None)),
        |bytes| Outbound::Batch(BatchLine { bytes, slot }),
    )
}

/// Collect one batch's answers and queue them as one line. It always accepts
/// the next answer, so neither the reader nor a call ever waits for it.
pub(crate) async fn collect(
    mut answered: mpsc::Receiver<Outbound>,
    output: mpsc::Sender<Outbound>,
    mut answers: BatchAnswers,
    slot: BatchSlot,
) {
    while let Some(answer) = answered.recv().await {
        // Members are single messages: a batch cannot hold another batch.
        if let Outbound::Response(answer) = answer {
            answers.push(answer);
        }
    }
    if let Some(line) = answers.finish(Some(slot)) {
        let _send_result = output.send(line).await;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{BatchAnswers, BatchSlots, Outbound};
    use crate::protocol::{JsonRpcResponse, RequestId};

    fn answer(id: i64, size: usize) -> JsonRpcResponse {
        JsonRpcResponse::success(RequestId::Integer(id), json!("x".repeat(size)))
    }

    fn line(answers: BatchAnswers) -> Value {
        match answers.finish(None) {
            Some(Outbound::Batch(line)) => {
                serde_json::from_slice(&line.bytes).unwrap_or_else(|error| panic!("line: {error}"))
            }
            Some(Outbound::Response(response)) => json!(response),
            None => Value::Null,
        }
    }

    #[test]
    fn answers_never_hold_more_than_one_line_and_an_oversized_batch_names_every_request() {
        let maximum = 1_024;
        let mut fitting = BatchAnswers::new(maximum);
        let mut oversized = BatchAnswers::new(maximum);
        for id in 0..8 {
            fitting.push(answer(id, 40));
            oversized.push(answer(id, 400));
            for line in [&fitting, &oversized]
                .into_iter()
                .filter_map(|answers| answers.line.as_ref())
            {
                assert!(line.bytes.capacity() <= maximum);
            }
        }
        assert!(fitting.line.is_some());
        assert!(oversized.line.is_none(), "refused answers were kept");
        let fitting = line(fitting);
        let oversized = line(oversized);
        for (answers, succeeded) in [(&fitting, true), (&oversized, false)] {
            let answers = answers.as_array().unwrap_or_else(|| panic!("{answers}"));
            assert_eq!(answers.len(), 8);
            for (id, answer) in (0_i64..).zip(answers) {
                assert_eq!(answer["id"], id);
                assert_eq!(answer["result"].is_string(), succeeded, "{answer}");
            }
        }
        assert_eq!(oversized[0]["error"]["data"]["code"], "output_too_large");
    }

    #[test]
    fn a_batch_line_may_fill_the_bound_but_not_pass_it() {
        let batch = |maximum| {
            let mut answers = BatchAnswers::new(maximum);
            answers.push(answer(1, 40));
            answers.push(answer(2, 40));
            line(answers)
        };
        let exact = json!([answer(1, 40), answer(2, 40)]);
        let bytes = exact.to_string().len();
        assert_eq!(batch(bytes), exact);
        assert_ne!(batch(bytes - 1), exact);
    }

    #[test]
    fn errors_that_do_not_fit_either_become_one() {
        let mut answers = BatchAnswers::new(128);
        for id in 0..4 {
            answers.push(answer(id, 400));
        }
        let answer = line(answers);
        assert!(answer["id"].is_null());
        assert_eq!(answer["error"]["data"]["code"], "output_too_large");
        assert_eq!(line(BatchAnswers::new(128)), Value::Null);
    }

    #[test]
    fn a_slot_is_free_again_only_after_its_line_is_written() {
        let slots = BatchSlots::new(1);
        let slot = slots.admit();
        assert!(slot.is_some());
        let mut answers = BatchAnswers::new(1_024);
        answers.push(answer(1, 1));
        let Some(Outbound::Batch(line)) = answers.finish(slot) else {
            panic!("one answer is a batch line");
        };
        assert!(slots.admit().is_none(), "an unwritten line freed its slot");
        line.written();
        assert!(slots.admit().is_some());
    }
}
