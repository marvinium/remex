use std::time::Duration;

use super::cell_width::{columns, extends_previous, ZERO_WIDTH_JOINER};
use super::inert_text::inert;

pub(super) const LONE_ESC_AFTER: Duration = Duration::from_millis(30);

const ESC: u8 = 0x1b;
const CTRL_C: u8 = 0x03;
const CTRL_D: u8 = 0x04;
const BACKSPACE: u8 = 0x08;
const DELETE: u8 = 0x7f;
const PASTE_START: &[u8] = b"200";
const PASTE_END: &[u8] = b"\x1b[201~";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Action {
    Echo(String),
    Erase(usize),
    Submit(String),
    Discard,
    Interrupt,
    CtrlC,
    Quit,
}

#[derive(Debug, Default)]
enum State {
    #[default]
    Ground,
    Escape,
    Csi(Vec<u8>),
    Ss3,
    AltChar {
        continuations_left: u8,
    },
    StringSequence {
        after_esc: bool,
    },
    Paste(Vec<u8>),
}

#[derive(Debug, Default)]
pub(super) struct Reader {
    draft: String,
    state: State,
    partial: Vec<u8>,
}

impl Reader {
    pub(super) fn feed(&mut self, bytes: &[u8]) -> Vec<Action> {
        let mut actions = Vec::new();
        for &byte in bytes {
            self.byte(byte, &mut actions);
        }
        actions
    }

    pub(super) fn draft_is_empty(&self) -> bool {
        self.draft.is_empty()
    }

    pub(super) fn awaiting_escape(&self) -> bool {
        matches!(self.state, State::Escape)
    }

    pub(super) fn escape_timed_out(&mut self) -> Vec<Action> {
        if !self.awaiting_escape() {
            return Vec::new();
        }
        self.state = State::Ground;
        vec![Action::Interrupt]
    }

    fn byte(&mut self, byte: u8, actions: &mut Vec<Action>) {
        match std::mem::take(&mut self.state) {
            State::Ground => self.ground(byte, actions),
            State::Escape => self.escape(byte, actions),
            State::Csi(params) => self.csi(params, byte, actions),
            State::Ss3 => {}
            State::AltChar { continuations_left } => {
                if !(0x80..=0xbf).contains(&byte) {
                    self.ground(byte, actions);
                } else if continuations_left > 1 {
                    self.state = State::AltChar { continuations_left: continuations_left - 1 };
                }
            }
            State::StringSequence { after_esc } => {
                let ended = byte == 0x07 || (after_esc && byte == b'\\');
                if !ended {
                    self.state = State::StringSequence { after_esc: byte == ESC };
                }
            }
            State::Paste(mut block) => {
                block.push(byte);
                if block.ends_with(PASTE_END) {
                    block.truncate(block.len() - PASTE_END.len());
                    self.paste(&block, actions);
                } else {
                    self.state = State::Paste(block);
                }
            }
        }
    }

    fn ground(&mut self, byte: u8, actions: &mut Vec<Action>) {
        if byte >= 0x20 && byte != DELETE {
            self.partial.push(byte);
            self.flush_partial(false, actions);
            return;
        }
        self.flush_partial(true, actions);
        match byte {
            ESC => self.state = State::Escape,
            DELETE | BACKSPACE => {
                if let Some(columns) = self.erase_last_character() {
                    actions.push(Action::Erase(columns));
                }
            }
            b'\r' | b'\n' if !self.draft.is_empty() => {
                let draft = std::mem::take(&mut self.draft);
                let blank = draft.trim().is_empty();
                actions.push(if blank { Action::Discard } else { Action::Submit(draft) });
            }
            CTRL_C => actions.push(Action::CtrlC),
            CTRL_D if self.draft.is_empty() => actions.push(Action::Quit),
            b'\t' => self.append("\t", actions),
            _ => {}
        }
    }

    fn escape(&mut self, byte: u8, actions: &mut Vec<Action>) {
        match byte {
            b'[' => self.state = State::Csi(Vec::new()),
            b'O' => self.state = State::Ss3,
            b']' | b'_' => self.state = State::StringSequence { after_esc: false },
            0xc2..=0xdf => self.state = State::AltChar { continuations_left: 1 },
            0xe0..=0xef => self.state = State::AltChar { continuations_left: 2 },
            0xf0..=0xf4 => self.state = State::AltChar { continuations_left: 3 },
            ESC => {
                actions.push(Action::Interrupt);
                self.state = State::Escape;
            }
            _ => {}
        }
    }

    fn csi(&mut self, mut params: Vec<u8>, byte: u8, actions: &mut Vec<Action>) {
        match byte {
            0x20..=0x3f => {
                params.push(byte);
                self.state = State::Csi(params);
            }
            b'~' if params == PASTE_START => self.state = State::Paste(Vec::new()),
            0x40..=0x7e => {}
            _ => self.ground(byte, actions),
        }
    }

    fn flush_partial(&mut self, force: bool, actions: &mut Vec<Action>) {
        if self.partial.is_empty() {
            return;
        }
        match std::str::from_utf8(&self.partial) {
            Ok(text) => {
                let text = text.to_string();
                self.partial.clear();
                self.append(&inert(&text), actions);
            }
            Err(err) if err.error_len().is_none() && !force => {}
            Err(_) => {
                let text = String::from_utf8_lossy(&self.partial).into_owned();
                self.partial.clear();
                self.append(&text, actions);
            }
        }
    }

    fn erase_last_character(&mut self) -> Option<usize> {
        let mut last = self.draft.pop()?;
        while extends_previous(last) || self.draft.ends_with(ZERO_WIDTH_JOINER) {
            let Some(previous) = self.draft.pop() else { break };
            last = previous;
        }
        Some(columns(last))
    }

    fn paste(&mut self, block: &[u8], actions: &mut Vec<Action>) {
        let text = String::from_utf8_lossy(block).replace("\r\n", "\n").replace('\r', "\n");
        self.append(&inert(&text), actions);
    }

    fn append(&mut self, text: &str, actions: &mut Vec<Action>) {
        if text.is_empty() {
            return;
        }
        self.draft.push_str(text);
        if let Some(Action::Echo(echoed)) = actions.last_mut() {
            echoed.push_str(text);
        } else {
            actions.push(Action::Echo(text.to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    enum Step<'a> {
        Bytes(&'a [u8]),
        Timeout,
    }
    use Step::{Bytes, Timeout};

    fn echo(text: &str) -> Action {
        Action::Echo(text.into())
    }

    fn submit(text: &str) -> Action {
        Action::Submit(text.into())
    }

    fn run(steps: &[Step<'_>]) -> (Vec<Action>, String) {
        let mut reader = Reader::default();
        let mut actions = Vec::new();
        for step in steps {
            match step {
                Bytes(bytes) => actions.extend(reader.feed(bytes)),
                Timeout => actions.extend(reader.escape_timed_out()),
            }
        }
        (actions, reader.draft)
    }

    #[test]
    fn each_input_yields_its_actions_and_leaves_the_draft() {
        let cases: Vec<(&str, Vec<Step<'_>>, Vec<Action>, &str)> = vec![
            ("typed text is echoed and kept", vec![Bytes(b"hi")], vec![echo("hi")], "hi"),
            ("enter submits the draft", vec![Bytes(b"hi\r")], vec![echo("hi"), submit("hi")], ""),
            (
                "a line feed submits outside a paste",
                vec![Bytes(b"hi\n")],
                vec![echo("hi"), submit("hi")],
                "",
            ),
            ("enter on an empty draft does nothing", vec![Bytes(b"\r\r")], vec![], ""),
            (
                "enter on a whitespace-only draft discards it without submitting",
                vec![Bytes(b" \t \r")],
                vec![echo(" \t "), Action::Discard],
                "",
            ),
            (
                "enter on a pasted blank block discards it",
                vec![Bytes(b"\x1b[200~\r\n \n\x1b[201~\r")],
                vec![echo("\n \n"), Action::Discard],
                "",
            ),
            (
                "typing after a discarded draft starts a fresh one",
                vec![Bytes(b"  \rhi\r")],
                vec![echo("  "), Action::Discard, echo("hi"), submit("hi")],
                "",
            ),
            (
                "a message with surrounding whitespace is submitted as typed",
                vec![Bytes(b" hi \r")],
                vec![echo(" hi "), submit(" hi ")],
                "",
            ),
            (
                "backspace and delete erase the last character",
                vec![Bytes(b"abc\x7f\x08d")],
                vec![echo("abc"), Action::Erase(1), Action::Erase(1), echo("d")],
                "ad",
            ),
            ("erasing an empty draft does nothing", vec![Bytes(b"\x7f")], vec![], ""),
            (
                "backspace removes a whole multi-byte character",
                vec![Bytes("é\x7f".as_bytes())],
                vec![echo("é"), Action::Erase(1)],
                "",
            ),
            (
                "a pasted block joins the draft whole with its newlines",
                vec![Bytes(b"say \x1b[200~one\r\ntwo\rthree\x1b[201~\r")],
                vec![echo("say one\ntwo\nthree"), submit("say one\ntwo\nthree")],
                "",
            ),
            (
                "enter inside a paste does not submit",
                vec![Bytes(b"\x1b[200~a\rb\n"), Bytes(b"c\x1b[201~")],
                vec![echo("a\nb\nc")],
                "a\nb\nc",
            ),
            (
                "a paste end marker split across reads still ends the paste",
                vec![Bytes(b"\x1b[200~x\x1b[2"), Bytes(b"01~y")],
                vec![echo("xy")],
                "xy",
            ),
            (
                "control bytes inside a paste are dropped but tabs stay",
                vec![Bytes(b"\x1b[200~a\tb\x03\x04\x1b[201~")],
                vec![echo("a\tb")],
                "a\tb",
            ),
            (
                "arrow keys are dropped",
                vec![Bytes(b"a\x1b[A\x1b[1;5D\x1bOPb")],
                vec![echo("ab")],
                "ab",
            ),
            (
                "an OSC reply is dropped up to its terminator",
                vec![Bytes(b"\x1b]11;rgb:0/0/0\x1b\\x\x1b]0;t\x07y")],
                vec![echo("xy")],
                "xy",
            ),
            ("an alt-modified key is dropped", vec![Bytes(b"\x1bfz")], vec![echo("z")], "z"),
            (
                "a lone esc interrupts once the timeout passes",
                vec![Bytes(b"\x1b"), Timeout],
                vec![Action::Interrupt],
                "",
            ),
            ("an esc still waiting has not interrupted yet", vec![Bytes(b"\x1b")], vec![], ""),
            (
                "an esc followed by a sequence in a later read is a sequence",
                vec![Bytes(b"\x1b"), Bytes(b"[B"), Timeout],
                vec![],
                "",
            ),
            (
                "a timeout outside an escape does nothing",
                vec![Bytes(b"q"), Timeout],
                vec![echo("q")],
                "q",
            ),
            (
                "esc esc is one interrupt and then a waiting esc",
                vec![Bytes(b"\x1b\x1b"), Timeout],
                vec![Action::Interrupt, Action::Interrupt],
                "",
            ),
            (
                "ctrl c is reported whatever the draft",
                vec![Bytes(b"ab\x03")],
                vec![echo("ab"), Action::CtrlC],
                "ab",
            ),
            ("ctrl d on an empty draft quits", vec![Bytes(b"\x04")], vec![Action::Quit], ""),
            ("ctrl d on a draft does nothing", vec![Bytes(b"ab\x04")], vec![echo("ab")], "ab"),
            (
                "a character split across reads arrives whole",
                vec![Bytes(&[0xe4, 0xbd]), Bytes(&[0xa0, b'!'])],
                vec![echo("\u{4f60}!")],
                "\u{4f60}!",
            ),
            (
                "an emoji split byte by byte arrives whole",
                vec![Bytes(&[0xf0]), Bytes(&[0x9f]), Bytes(&[0x98]), Bytes(&[0x80])],
                vec![echo("\u{1f600}")],
                "\u{1f600}",
            ),
            (
                "an invalid byte becomes a replacement character",
                vec![Bytes(&[b'a', 0xff, b'b'])],
                vec![echo("a\u{fffd}b")],
                "a\u{fffd}b",
            ),
            (
                "an alt-modified non-ascii character is dropped whole",
                vec![Bytes("a\x1b\u{e9}b\x1b\u{4f60}c".as_bytes())],
                vec![echo("abc")],
                "abc",
            ),
            (
                "an alt-modified character split across reads is dropped whole",
                vec![Bytes(&[0x1b, 0xe4]), Bytes(&[0xbd, 0xa0, b'z'])],
                vec![echo("z")],
                "z",
            ),
            (
                "alt with shift p x or caret is a dropped key and typing goes on",
                vec![Bytes(b"\x1bPhi\x1bX \x1b^there\r")],
                vec![echo("hi there"), submit("hi there")],
                "",
            ),
            (
                "an application string reply is dropped up to its terminator",
                vec![Bytes(b"\x1b_Gi=1;OK\x1b\\x")],
                vec![echo("x")],
                "x",
            ),
            (
                "a typed c1 control character is dropped like a pasted one",
                vec![Bytes("a\u{9d}7501;state=done\u{9c}b".as_bytes())],
                vec![echo("a7501;state=doneb")],
                "a7501;state=doneb",
            ),
            (
                "backspace erases a wide character over two columns",
                vec![Bytes("\u{4f60}\u{597d}\x7f\x7f".as_bytes())],
                vec![echo("\u{4f60}\u{597d}"), Action::Erase(2), Action::Erase(2)],
                "",
            ),
            (
                "backspace erases a base character together with its combining marks",
                vec![Bytes("xe\u{301}\u{323}\x7f".as_bytes())],
                vec![echo("xe\u{301}\u{323}"), Action::Erase(1)],
                "x",
            ),
            (
                "backspace erases a joined emoji sequence whole",
                vec![Bytes("x\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\x7f".as_bytes())],
                vec![echo("x\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}"), Action::Erase(2)],
                "x",
            ),
            (
                "backspace erases an emoji with its skin tone modifier and variation selector",
                vec![Bytes("x\u{1f44d}\u{1f3fd}\u{fe0f}\x7f".as_bytes())],
                vec![echo("x\u{1f44d}\u{1f3fd}\u{fe0f}"), Action::Erase(2)],
                "x",
            ),
            (
                "backspace over a lone combining mark erases no column",
                vec![Bytes("\u{301}\x7f".as_bytes())],
                vec![echo("\u{301}"), Action::Erase(0)],
                "",
            ),
            (
                "other control bytes are dropped",
                vec![Bytes(b"a\x01\x02b\tc")],
                vec![echo("ab\tc")],
                "ab\tc",
            ),
        ];
        for (name, steps, expected, draft) in cases {
            let (actions, left) = run(&steps);
            assert_eq!(actions, expected, "{name}");
            assert_eq!(left, draft, "{name}");
        }
    }
}
