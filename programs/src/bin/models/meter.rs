//! Finds in the answer of a provider how many tokens it took.

use serde_json::Value;

/// Answers that are longer than this are not looked at.
const LONGEST: usize = 32 << 20;
/// About how many bytes a token has, if nobody says how many there were.
const BYTES_PER_TOKEN: u64 = 4;

/// Reads along while an answer goes through.
pub struct Meter {
    is_stream: bool,
    /// The line of a stream that is not complete, or all of another answer.
    waiting: Vec<u8>,
    events: u64,
    bytes: u64,
    input: u64,
    output: u64,
}

impl Meter {
    pub const fn new(is_stream: bool) -> Self {
        Self {
            is_stream,
            waiting: Vec::new(),
            events: 0,
            bytes: 0,
            input: 0,
            output: 0,
        }
    }

    pub fn feed(&mut self, data: &[u8]) {
        self.bytes += data.len() as u64;
        if self.waiting.len() + data.len() > LONGEST {
            self.waiting.clear();
            return;
        }
        self.waiting.extend_from_slice(data);
        if !self.is_stream {
            return;
        }
        while let Some(end) = self.waiting.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.waiting.drain(..=end).collect();
            if let Some(data) = line.strip_prefix(b"data:") {
                self.events += 1;
                self.look_at(data);
            }
        }
    }

    fn look_at(&mut self, data: &[u8]) {
        let Ok(value) = serde_json::from_slice::<Value>(data) else {
            return;
        };
        // OpenAI has it at the top or in `response`, and Anthropic also in `message`.
        for place in [&value, &value["response"], &value["message"]] {
            let usage = &place["usage"];
            let sum = |names: &[&str]| {
                let numbers = names.iter().filter_map(|name| usage[name].as_u64());
                numbers.fold(0, u64::saturating_add)
            };
            let input = [
                "prompt_tokens",
                "input_tokens",
                "cache_creation_input_tokens",
                "cache_read_input_tokens",
            ];
            // Later ones include what was said before.
            self.input = self.input.max(sum(&input));
            self.output = self
                .output
                .max(sum(&["completion_tokens", "output_tokens"]));
        }
    }

    /// The tokens that went in and came out, for a request with this many bytes.
    pub fn finish(mut self, request: usize) -> (u64, u64) {
        if !self.is_stream {
            let answer = std::mem::take(&mut self.waiting);
            self.look_at(&answer);
        }
        let guess = match self.is_stream {
            // Nearly always one token each.
            true => self.events,
            false => self.bytes / BYTES_PER_TOKEN,
        };
        let or = |known: u64, guess: u64| if known > 0 { known } else { guess };
        (
            or(self.input, request as u64 / BYTES_PER_TOKEN),
            or(self.output, guess),
        )
    }
}

/// About how many tokens a request will take, until it has ended.
pub fn estimate(body: &Value, len: usize) -> u64 {
    /// When a request does not say how long the answer can be.
    const USUAL: u64 = 1024;
    let limits = ["max_tokens", "max_completion_tokens", "max_output_tokens"];
    let limit = limits.iter().find_map(|name| body[name].as_u64());
    (len as u64 / BYTES_PER_TOKEN).saturating_add(limit.unwrap_or(USUAL))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(is_stream: bool, parts: &[&str]) -> (u64, u64) {
        let mut meter = Meter::new(is_stream);
        parts.iter().for_each(|part| meter.feed(part.as_bytes()));
        meter.finish(400)
    }

    #[test]
    fn finds_usage() {
        let answer = r#"{"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":3}}"#;
        assert_eq!(
            count(false, &answer.split_inclusive(':').collect::<Vec<_>>()),
            (12, 3)
        );
        let stream = [
            "data: {\"choices\":[1],\"us",
            "age\":null}\n\nda",
            "ta: {\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":6}}\n\ndata: [DONE]\n\n",
        ];
        assert_eq!(count(true, &stream), (5, 6));
        let anthropic = [
            "event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":5,\"cache_read_input_tokens\":7,\"output_tokens\":1}}}\n",
            "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":9}}\n",
        ];
        assert_eq!(count(true, &anthropic), (12, 9));
        // Without any, it is estimated.
        assert_eq!(count(true, &["data: {}\n", "data: {}\n"]), (100, 2));
        assert_eq!(count(false, &["12345678"]), (100, 2));
    }
}
