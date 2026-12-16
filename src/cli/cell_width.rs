pub(super) const ZERO_WIDTH_JOINER: char = '\u{200d}';

pub(super) fn extends_previous(c: char) -> bool {
    matches!(
        u32::from(c),
        0x0300..=0x036f
            | 0x1ab0..=0x1aff
            | 0x1dc0..=0x1dff
            | 0x200b..=0x200f
            | 0x20d0..=0x20ff
            | 0xfe00..=0xfe0f
            | 0xfe20..=0xfe2f
            | 0x1f3fb..=0x1f3ff
            | 0xe0020..=0xe007f
            | 0xe0100..=0xe01ef
    )
}

fn wide(c: char) -> bool {
    matches!(
        u32::from(c),
        0x1100..=0x115f
            | 0x2e80..=0x303e
            | 0x3041..=0x33ff
            | 0x3400..=0x4dbf
            | 0x4e00..=0x9fff
            | 0xa000..=0xa4cf
            | 0xac00..=0xd7a3
            | 0xf900..=0xfaff
            | 0xfe30..=0xfe4f
            | 0xff00..=0xff60
            | 0xffe0..=0xffe6
            | 0x1f300..=0x1f64f
            | 0x1f900..=0x1f9ff
            | 0x1fa70..=0x1faff
            | 0x20000..=0x3fffd
    )
}

pub(super) fn columns(c: char) -> usize {
    if extends_previous(c) {
        0
    } else if wide(c) {
        2
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_character_takes_the_columns_a_terminal_gives_it() {
        let cases = [
            ('a', 1),
            ('\u{e9}', 1),
            ('\u{3b1}', 1),
            ('\u{4f60}', 2),
            ('\u{ac00}', 2),
            ('\u{3042}', 2),
            ('\u{ff21}', 2),
            ('\u{1f600}', 2),
            ('\u{1f44d}', 2),
            ('\u{1f9d1}', 2),
            ('\u{20bb7}', 2),
            ('\u{301}', 0),
            ('\u{200d}', 0),
            ('\u{fe0f}', 0),
            ('\u{1f3fd}', 0),
            ('\u{e0067}', 0),
        ];
        for (c, expected) in cases {
            assert_eq!(columns(c), expected, "{c:?}");
        }
    }
}
