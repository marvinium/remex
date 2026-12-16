pub(super) fn inert(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inert_text_keeps_newlines_and_tabs_and_drops_every_other_control_character() {
        let cases = [
            ("plain", "plain"),
            ("line\n\tindent", "line\n\tindent"),
            ("crlf\r\n", "crlf\n"),
            ("\x1b]7501;state=done:app=remex\x1b\\", "]7501;state=done:app=remex\\"),
            ("bell\x07 nul\0 del\x7f", "bell nul del"),
            ("c1 \u{80}\u{9b}31m \u{9f}end", "c1 31m end"),
            ("caf\u{e9} \u{a0}\u{1f600}", "caf\u{e9} \u{a0}\u{1f600}"),
        ];
        for (text, expected) in cases {
            assert_eq!(inert(text), expected, "{text:?}");
        }
    }
}
