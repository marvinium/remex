use std::ops::Range;

pub(crate) const MAX_LINES: usize = 2000;
pub(crate) const MAX_BYTES: usize = 50 * 1024;
pub(crate) const MAX_LINE_CHARS: usize = 2000;

pub(crate) fn truncate(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let end = text.floor_char_boundary(max_bytes);
    let omitted = text.len() - end;
    format!("{}\n\n… [output truncated, {omitted} bytes omitted]", &text[..end])
}

pub(crate) fn end_clear_of(spans: &[Range<usize>], mut end: usize) -> usize {
    while let Some(span) = spans.iter().find(|span| span.start < end && end < span.end) {
        end = span.start;
    }
    end
}

pub(crate) fn start_clear_of(spans: &[Range<usize>], mut start: usize) -> usize {
    while let Some(span) = spans.iter().find(|span| span.start < start && start < span.end) {
        start = span.end;
    }
    start
}

pub(crate) fn first_chars(line: &str, chars: usize) -> Option<&str> {
    line.char_indices().nth(chars).map(|(end, _)| &line[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_never_lands_strictly_inside_a_span_and_moves_only_to_drop_it() {
        let cases = [
            (vec![], 5, 5, 5),
            (vec![(2, 4)], 5, 5, 5),
            (vec![(2, 4)], 2, 2, 2),
            (vec![(2, 4)], 4, 4, 4),
            (vec![(2, 8)], 5, 2, 8),
            (vec![(2, 8), (6, 12)], 7, 2, 12),
            (vec![(6, 12), (2, 8)], 10, 2, 12),
            (vec![(0, 100)], 50, 0, 100),
        ];
        for (bounds, at, end, start) in cases {
            let spans: Vec<Range<usize>> = bounds.iter().map(|&(from, to)| from..to).collect();
            assert_eq!(end_clear_of(&spans, at), end, "end at {at} in {spans:?}");
            assert_eq!(start_clear_of(&spans, at), start, "start at {at} in {spans:?}");
        }
    }
}
