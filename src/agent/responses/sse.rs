const LINE_END: u8 = b'\n';
const CARRIAGE_RETURN: u8 = b'\r';
const COMMENT_START: u8 = b':';
const FIELD_SEPARATOR: u8 = b':';
const DATA_FIELD: &[u8] = b"data";
const DONE_PAYLOAD: &str = "[DONE]";

pub(crate) const FRAME_CAP: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Oversized {
    pub(crate) cap: usize,
}

#[derive(Debug)]
pub(crate) struct SseParser {
    line: Vec<u8>,
    data: Option<String>,
    cap: usize,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::capped_at(FRAME_CAP)
    }
}

impl SseParser {
    pub(crate) fn capped_at(cap: usize) -> Self {
        Self { line: Vec::new(), data: None, cap }
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) -> Result<Vec<String>, Oversized> {
        let mut payloads = Vec::new();
        let mut rest = chunk;
        while let Some(end) = rest.iter().position(|&byte| byte == LINE_END) {
            fits(self.line.len() + end, self.cap)?;
            self.line.extend_from_slice(&rest[..end]);
            rest = &rest[end + 1..];
            let mut line = std::mem::take(&mut self.line);
            self.take_line(&line, &mut payloads)?;
            line.clear();
            self.line = line;
        }
        fits(self.line.len() + rest.len(), self.cap)?;
        self.line.extend_from_slice(rest);
        Ok(payloads)
    }

    fn take_line(&mut self, line: &[u8], payloads: &mut Vec<String>) -> Result<(), Oversized> {
        let line = line.strip_suffix(&[CARRIAGE_RETURN]).unwrap_or(line);
        if line.is_empty() {
            if let Some(data) = self.data.take().filter(|data| data != DONE_PAYLOAD) {
                payloads.push(data);
            }
            return Ok(());
        }
        if line[0] == COMMENT_START {
            return Ok(());
        }
        let (field, value) = match line.iter().position(|&byte| byte == FIELD_SEPARATOR) {
            Some(colon) => (&line[..colon], &line[colon + 1..]),
            None => (line, &line[line.len()..]),
        };
        if field != DATA_FIELD {
            return Ok(());
        }
        let value = value.strip_prefix(b" ").unwrap_or(value);
        let value = String::from_utf8_lossy(value);
        match &mut self.data {
            Some(data) => {
                fits(data.len() + 1 + value.len(), self.cap)?;
                data.push('\n');
                data.push_str(&value);
            }
            None => self.data = Some(value.into_owned()),
        }
        Ok(())
    }
}

fn fits(len: usize, cap: usize) -> Result<(), Oversized> {
    match len > cap {
        true => Err(Oversized { cap }),
        false => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::backend_factory::test_endpoints::REASONING_THEN_CALL_SSE;

    const MIXED_SSE: &str = concat!(
        ": keep-alive\r\n",
        "\r\n",
        "event: response.output_text.delta\r\n",
        "id: 7\r\n",
        "retry: 1000\r\n",
        "data: {\"delta\":\"caf\u{e9} \u{1f980}\"}\r\n",
        "\r\n",
        "data:first\n",
        "data:  second\n",
        "data\n",
        "\n",
        "data: [DONE]\n",
        "\n",
        "data: unfinished",
    );

    fn whole(input: &str) -> Vec<String> {
        SseParser::default().push(input.as_bytes()).expect("a small stream fits")
    }

    fn pushed(parser: &mut SseParser, chunk: &[u8]) -> Vec<String> {
        parser.push(chunk).expect("a small chunk fits")
    }

    #[test]
    fn bytes_split_at_every_offset_of_a_fixture_yield_the_same_payloads() {
        for fixture in [REASONING_THEN_CALL_SSE, MIXED_SSE] {
            let bytes = fixture.as_bytes();
            let want = whole(fixture);
            for offset in 0..=bytes.len() {
                let mut parser = SseParser::default();
                let mut got = pushed(&mut parser, &bytes[..offset]);
                got.extend(pushed(&mut parser, &bytes[offset..]));
                assert_eq!(got, want, "split at {offset}");
            }
            let mut parser = SseParser::default();
            let one_by_one: Vec<String> = bytes
                .iter()
                .flat_map(|byte| pushed(&mut parser, std::slice::from_ref(byte)))
                .collect();
            assert_eq!(one_by_one, want, "one byte at a time");
        }
    }

    #[test]
    fn every_frame_of_a_recorded_stream_is_one_payload() {
        let payloads = whole(REASONING_THEN_CALL_SSE);
        assert_eq!(payloads.len(), 9);
        assert!(payloads.iter().all(|payload| payload.starts_with("{\"type\":\"response.")));
    }

    #[test]
    fn a_mixed_stream_yields_only_its_finished_data_frames() {
        let want = ["{\"delta\":\"caf\u{e9} \u{1f980}\"}", "first\n second\n"];
        assert_eq!(whole(MIXED_SSE), want);
    }

    #[test]
    fn small_streams_frame_as_the_rules_say() {
        let table: &[(&str, &str, &[&str])] = &[
            ("one frame", "data: a\n\n", &["a"]),
            ("crlf endings", "data: a\r\n\r\n", &["a"]),
            ("only one leading space goes", "data:  a\n\n", &[" a"]),
            ("no space after the colon", "data:a\n\n", &["a"]),
            ("data lines join with a newline", "data: a\ndata: b\n\n", &["a\nb"]),
            ("a comment yields nothing", ": ping\n\n", &[]),
            ("event id and retry lines are ignored", "event: x\nid: 1\nretry: 5\n\n", &[]),
            ("an event line does not split data", "data: a\nevent: x\ndata: b\n\n", &["a\nb"]),
            ("done is dropped", "data: [DONE]\n\n", &[]),
            ("done among data is a payload", "data: [DONE]\ndata: x\n\n", &["[DONE]\nx"]),
            ("an unfinished frame is dropped", "data: a\n", &[]),
            ("a line without a newline is dropped", "data: a", &[]),
            ("blank lines alone yield nothing", "\n\n\r\n", &[]),
            ("an empty data value is a payload", "data:\n\n", &[""]),
            ("two frames", "data: a\n\ndata: b\n\n", &["a", "b"]),
            ("only one carriage return goes", "data: a\r\r\n\n", &["a\r"]),
            ("unknown fields are ignored", "foo: bar\ndata: a\n\n", &["a"]),
        ];
        for (name, input, want) in table {
            assert_eq!(whole(input), *want, "{name}");
        }
    }

    #[test]
    fn a_frame_finished_in_a_later_chunk_is_yielded_by_that_chunk() {
        let mut parser = SseParser::default();
        assert!(pushed(&mut parser, b"data: a\n").is_empty());
        assert!(pushed(&mut parser, b"data: b").is_empty());
        assert_eq!(pushed(&mut parser, b"\n\n"), ["a\nb"]);
    }

    #[test]
    fn a_utf8_sequence_split_across_chunks_decodes_whole() {
        let bytes = "data: \u{1f980}\n\n".as_bytes();
        let mut parser = SseParser::default();
        assert!(pushed(&mut parser, &bytes[..8]).is_empty());
        assert_eq!(pushed(&mut parser, &bytes[8..]), ["\u{1f980}"]);
    }

    #[test]
    fn a_line_or_a_frame_past_the_cap_fails_the_stream_and_one_at_the_cap_passes() {
        const CAP: usize = 10;
        type Case<'a> = (&'a str, &'a [&'a str], Option<&'a [&'a str]>);
        let table: &[Case] = &[
            ("a line at the cap", &["data: abcd\n\n"], Some(&["abcd"])),
            ("a line past the cap", &["data: abcde\n\n"], None),
            ("an unfinished line past the cap", &["data: abcde"], None),
            ("a line past the cap across chunks", &["data: ab", "cde\n"], None),
            ("a comment past the cap", &[": keep-alive\n"], None),
            ("joined data at the cap", &["data: abcd\ndata: efg\n\n"], Some(&["abcd\nefg"])),
            ("joined data past the cap", &["data: abcd\ndata: efgh\ndata: i\n\n"], None),
            (
                "frames each under the cap",
                &["data: abcd\n\ndata: efgh\n\n"],
                Some(&["abcd", "efgh"]),
            ),
        ];
        for (name, chunks, want) in table {
            let mut parser = SseParser::capped_at(CAP);
            let mut got = Ok(Vec::new());
            for chunk in *chunks {
                if let Ok(payloads) = &mut got {
                    match parser.push(chunk.as_bytes()) {
                        Ok(more) => payloads.extend(more),
                        Err(oversized) => got = Err(oversized),
                    }
                }
            }
            let want = want.map(|payloads| payloads.iter().map(|p| p.to_string()).collect());
            assert_eq!(got, want.ok_or(Oversized { cap: CAP }), "{name}");
        }
        assert_eq!(FRAME_CAP, 64 * 1024 * 1024);
    }
}
