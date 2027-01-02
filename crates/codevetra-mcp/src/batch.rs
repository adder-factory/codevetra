//! One bounded line for the answers to a JSON-RPC batch.
//!
//! An open batch holds one of the connection's batch slots until the writer has
//! written its line, and its answers together never outgrow one output line.
//! A client that stops reading therefore stops new batches from running, and
//! the memory its unread answers hold has a fixed bound.

use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use crate::{
    byte_budget::admit_bytes,
    protocol::{JsonRpcResponse, Outbound, RequestId},
};

/// Brackets around the answers, and the comma before each later one.
const FRAME_BYTES: usize = 2;
const SEPARATOR_BYTES: usize = 1;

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
    encoded: Vec<u8>,
    ids: Vec<Option<RequestId>>,
    maximum_bytes: usize,
    overflowed: bool,
}

impl BatchAnswers {
    pub(crate) const fn new(maximum_bytes: usize) -> Self {
        Self {
            encoded: Vec::new(),
            ids: Vec::new(),
            maximum_bytes,
            overflowed: false,
        }
    }

    /// Keep one answer. The first one past the line's bound releases them all;
    /// the batch is then answered with one short error per request.
    pub(crate) fn push(&mut self, answer: JsonRpcResponse) {
        if !self.overflowed && !self.append(&answer) {
            self.overflowed = true;
            self.encoded = Vec::new();
        }
        self.ids.push(answer.into_id());
    }

    fn append(&mut self, answer: &JsonRpcResponse) -> bool {
        // A JSON value always encodes; a failure is treated like an oversized one.
        let Ok(bytes) = serde_json::to_vec(answer) else {
            return false;
        };
        let separator = if self.encoded.is_empty() {
            0
        } else {
            SEPARATOR_BYTES
        };
        let held = self.encoded.len() + FRAME_BYTES + separator;
        if admit_bytes(held, bytes.len(), self.maximum_bytes).is_none() {
            return false;
        }
        if separator > 0 {
            self.encoded.push(b',');
        }
        self.encoded.extend_from_slice(&bytes);
        true
    }

    /// The finished line, or `None` when nothing in the batch asked for an answer.
    pub(crate) fn finish(self, slot: Option<BatchSlot>) -> Option<Outbound> {
        if self.ids.is_empty() {
            return None;
        }
        if self.overflowed {
            return Some(Self::too_large(self.ids, self.maximum_bytes, slot));
        }
        let mut bytes = Vec::with_capacity(self.encoded.len() + FRAME_BYTES);
        bytes.push(b'[');
        bytes.extend_from_slice(&self.encoded);
        bytes.push(b']');
        Some(Outbound::Batch(BatchLine { bytes, slot }))
    }

    /// One error per request, or a single one when even those do not fit.
    fn too_large(
        ids: Vec<Option<RequestId>>,
        maximum_bytes: usize,
        slot: Option<BatchSlot>,
    ) -> Outbound {
        let mut errors = Self::new(maximum_bytes);
        for id in ids {
            errors.push(JsonRpcResponse::too_large(id));
        }
        if errors.overflowed {
            return Outbound::Response(JsonRpcResponse::too_large(None));
        }
        errors
            .finish(slot)
            .unwrap_or_else(|| Outbound::Response(JsonRpcResponse::too_large(None)))
    }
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
            for answers in [&fitting, &oversized] {
                assert!(answers.encoded.len() <= maximum);
            }
        }
        assert_eq!(oversized.encoded.capacity(), 0, "refused answers were kept");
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
