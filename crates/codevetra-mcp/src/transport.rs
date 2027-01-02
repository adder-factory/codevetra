use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt},
    sync::mpsc,
};

use crate::{
    ServeError,
    protocol::{JsonRpcResponse, Outbound},
};

pub(crate) enum BoundedLine {
    Eof,
    Line(Vec<u8>),
    TooLarge,
}

pub(crate) async fn read_bounded_line<R>(
    reader: &mut R,
    maximum_bytes: usize,
) -> Result<BoundedLine, ServeError>
where
    R: AsyncBufRead + Unpin,
{
    let mut line = Vec::with_capacity(maximum_bytes.min(8_192));
    let mut overflowed = false;
    let mut saw_bytes = false;

    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|_| ServeError::InputReadFailed)?;
        if available.is_empty() {
            return Ok(finish_input(line, saw_bytes, overflowed));
        }

        saw_bytes = true;
        let (payload, terminated) = available
            .split_once(|&byte| byte == b'\n')
            .map_or((available, false), |(line, _)| (line, true));
        BoundedPayload {
            line: &mut line,
            overflowed: &mut overflowed,
            maximum_bytes,
        }
        .append(payload);

        let consumed = payload.len() + usize::from(terminated);
        reader.consume(consumed);
        if terminated {
            return Ok(finish_line(line, overflowed));
        }
    }
}

struct BoundedPayload<'a> {
    line: &'a mut Vec<u8>,
    overflowed: &'a mut bool,
    maximum_bytes: usize,
}

impl BoundedPayload<'_> {
    fn append(&mut self, payload: &[u8]) {
        if *self.overflowed {
            return;
        }
        if crate::byte_budget::admit_bytes(self.line.len(), payload.len(), self.maximum_bytes)
            .is_none()
        {
            *self.overflowed = true;
            return;
        }
        self.line.extend_from_slice(payload);
    }
}

fn finish_input(line: Vec<u8>, saw_bytes: bool, overflowed: bool) -> BoundedLine {
    if saw_bytes {
        finish_line(line, overflowed)
    } else {
        BoundedLine::Eof
    }
}

fn finish_line(line: Vec<u8>, overflowed: bool) -> BoundedLine {
    if overflowed {
        BoundedLine::TooLarge
    } else {
        BoundedLine::Line(line)
    }
}

pub(crate) async fn write_responses<W>(
    mut output: W,
    mut responses: mpsc::Receiver<Outbound>,
    maximum_bytes: usize,
) -> Result<(), ServeError>
where
    W: AsyncWrite + Unpin,
{
    while let Some(message) = responses.recv().await {
        match message {
            Outbound::Response(response) => {
                let encoded = encode_bounded(response, maximum_bytes)?;
                write_line(&mut output, encoded, maximum_bytes).await?;
            }
            Outbound::Batch(mut line) => {
                let encoded = std::mem::take(&mut line.bytes);
                write_line(&mut output, encoded, maximum_bytes).await?;
                line.written();
            }
        }
    }
    output
        .flush()
        .await
        .map_err(|_| ServeError::OutputWriteFailed)
}

/// Write one complete line, or nothing when it exceeds the bound or its newline
/// cannot be allocated.
async fn write_line<W>(
    output: &mut W,
    mut encoded: Vec<u8>,
    maximum_bytes: usize,
) -> Result<(), ServeError>
where
    W: AsyncWrite + Unpin,
{
    if encoded.len() > maximum_bytes {
        return Err(ServeError::OutputWriteFailed);
    }
    encoded
        .try_reserve_exact(1)
        .map_err(|_| ServeError::OutputWriteFailed)?;
    encoded.push(b'\n');
    output
        .write_all(&encoded)
        .await
        .map_err(|_| ServeError::OutputWriteFailed)
}

fn encode_bounded(response: JsonRpcResponse, maximum_bytes: usize) -> Result<Vec<u8>, ServeError> {
    if let Some(encoded) = encode_bounded_json(&response, maximum_bytes)? {
        return Ok(encoded);
    }
    encode_bounded_json(
        &JsonRpcResponse::too_large(response.into_id()),
        maximum_bytes,
    )?
    .ok_or(ServeError::OutputWriteFailed)
}

/// Serialize a compact stdio or owner frame, stopping before a write would
/// exceed the byte limit. Oversized frames return `Ok(None)` without a prefix.
///
/// # Errors
/// Returns an output error for allocation or serialization failures.
pub fn encode_bounded_json(
    value: &impl serde::Serialize,
    limit: usize,
) -> Result<Option<Vec<u8>>, ServeError> {
    let mut frame = Frame::new(limit);
    match serde_json::to_writer(&mut frame, value) {
        Ok(()) => Ok(Some(frame.bytes)),
        Err(error) if error.io_error_kind() == Some(std::io::ErrorKind::FileTooLarge) => Ok(None),
        Err(_) => Err(ServeError::OutputWriteFailed),
    }
}

/// One output line under construction. It never holds more than its limit.
pub(crate) struct Frame {
    pub(crate) bytes: Vec<u8>,
    limit: usize,
}

impl Frame {
    pub(crate) const fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }
}

impl std::io::Write for Frame {
    fn write(&mut self, input: &[u8]) -> std::io::Result<usize> {
        let size = crate::byte_budget::admit_bytes(self.bytes.len(), input.len(), self.limit)
            .ok_or(std::io::ErrorKind::FileTooLarge)?;
        if size > self.bytes.capacity() {
            let target = size
                .checked_next_power_of_two()
                .unwrap_or(self.limit)
                .max(256)
                .min(self.limit);
            self.bytes
                .try_reserve_exact(target - self.bytes.len())
                .map_err(|_| std::io::ErrorKind::OutOfMemory)?;
        }
        self.bytes.extend_from_slice(input);
        Ok(input.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bounded_input_drains_only_the_oversized_line_and_preserves_the_tail()
    -> Result<(), ServeError> {
        let mut reader = tokio::io::BufReader::with_capacity(3, b"abc\ntoolong\n\nend".as_slice());
        assert!(
            matches!(read_bounded_line(&mut reader, 3).await?, BoundedLine::Line(line) if line == b"abc")
        );
        assert!(matches!(
            read_bounded_line(&mut reader, 3).await?,
            BoundedLine::TooLarge
        ));
        assert!(
            matches!(read_bounded_line(&mut reader, 3).await?, BoundedLine::Line(line) if line.is_empty())
        );
        assert!(
            matches!(read_bounded_line(&mut reader, 3).await?, BoundedLine::Line(line) if line == b"end")
        );
        assert!(matches!(
            read_bounded_line(&mut reader, 3).await?,
            BoundedLine::Eof
        ));
        Ok(())
    }

    #[test]
    fn frame_stops_at_the_encoded_byte_limit_before_allocating_the_rest()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write as _;
        let mut frame = Frame::new(1000);
        frame.write_all(&[0; 999])?;
        assert!(frame.write_all(&[0; 20]).is_err());
        assert_eq!(frame.bytes.len(), 999);
        assert!(frame.bytes.capacity() <= frame.limit);
        assert_eq!(encode_bounded_json(&"\n", 4)?, Some(br#""\n""#.to_vec()));
        assert_eq!(encode_bounded_json(&"\n", 3)?, None);
        Ok(())
    }

    #[tokio::test]
    async fn a_line_past_the_bound_is_an_output_error_and_leaves_nothing_behind() {
        let mut output = Vec::new();
        assert!(write_line(&mut output, vec![b'x'; 5], 4).await.is_err());
        assert_eq!(output, b"");
        assert!(write_line(&mut output, vec![b'x'; 4], 4).await.is_ok());
        assert_eq!(output, b"xxxx\n");
    }
}
