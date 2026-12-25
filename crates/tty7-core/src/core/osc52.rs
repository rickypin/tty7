//! Takes OSC 52, a program's text for the clipboard, out of the output of a
//! pane whose host may not write it.
//!
//! The windows showing the pane act on the sequence in their emulators, so the
//! filter reads a stream the way vte does, down to what vte skips between an
//! `ESC` and the sequence it begins: a write this did not recognise would reach
//! the clipboard. It sits after everything else that takes sequences out of the
//! output, which could put one together from the bytes around what it took.

/// How an OSC 52 begins, after its `ESC`.
const INTRODUCER: &[u8] = b"]52;";

#[derive(Default)]
pub struct Osc52Filter {
    state: State,
}

#[derive(Default, Clone, Copy)]
enum State {
    /// Text, or a sequence of another kind: only an `ESC` begins a new one.
    #[default]
    Other,
    /// Behind an `ESC`, which has been handed on.
    Escape,
    /// This much of [`INTRODUCER`] has been read, and held back.
    Introducer(usize),
    /// In a write, which goes nowhere.
    Write,
}

impl Osc52Filter {
    /// What of `bytes`, and of what was held back before them, is to be handed
    /// on. Reads may cut the stream anywhere.
    ///
    /// A `\` takes the place of a write: with the `ESC` ahead of it, that ends a
    /// string there is none of, which does nothing, and leaves an emulator where
    /// the whole sequence would have. Without it, what came before the write and
    /// what follows could make up a sequence of their own.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut pass = Vec::with_capacity(bytes.len());
        let mut rest = bytes;
        while let Some((&byte, after)) = rest.split_first() {
            match self.state {
                State::Other => match memchr::memchr(0x1b, rest) {
                    Some(at) => {
                        pass.extend_from_slice(&rest[..=at]);
                        rest = &rest[at + 1..];
                        self.state = State::Escape;
                    }
                    None => {
                        pass.extend_from_slice(rest);
                        rest = &[];
                    }
                },
                State::Escape => {
                    rest = after;
                    if byte == INTRODUCER[0] {
                        self.state = State::Introducer(1);
                        continue;
                    }
                    pass.push(byte);
                    // Another `ESC` starts over; control characters act, and
                    // what is not ASCII is skipped, both without ending this.
                    if matches!(byte, 0x18 | 0x1a | 0x20..=0x7e) {
                        self.state = State::Other;
                    }
                }
                State::Introducer(read) => {
                    // Not held back with the rest: there could be any number.
                    if skipped_in_osc(byte) {
                        rest = after;
                    } else if byte == INTRODUCER[read] {
                        rest = after;
                        self.state = if read + 1 == INTRODUCER.len() {
                            pass.push(b'\\');
                            State::Write
                        } else {
                            State::Introducer(read + 1)
                        };
                    } else {
                        // Another OSC, or none after all. `byte` may be the
                        // `ESC` of the next sequence, and is judged afresh.
                        pass.extend_from_slice(&INTRODUCER[..read]);
                        self.state = State::Other;
                    }
                }
                State::Write => {
                    let end = rest
                        .iter()
                        .position(|b| matches!(b, 0x07 | 0x18 | 0x1a | 0x1b));
                    let Some(end) = end else {
                        break;
                    };
                    // The `BEL` was the write's own. An `ESC` that ends it,
                    // even as half of a string terminator, begins the next.
                    rest = &rest[end + usize::from(rest[end] == 0x07)..];
                    self.state = State::Other;
                }
            }
        }
        pass
    }
}

/// The control characters vte passes over inside an OSC.
fn skipped_in_osc(byte: u8) -> bool {
    byte < 0x20 && !matches!(byte, 0x07 | 0x18 | 0x1a | 0x1b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filtered(chunks: &[&[u8]]) -> Vec<u8> {
        let mut filter = Osc52Filter::default();
        chunks.iter().flat_map(|chunk| filter.feed(chunk)).collect()
    }

    /// Whatever way the stream is cut into reads, two or one byte at a time.
    fn assert_filtered(stream: &[u8], expected: &[u8]) {
        for cut in 0..=stream.len() {
            assert_eq!(
                filtered(&[&stream[..cut], &stream[cut..]])
                    .escape_ascii()
                    .to_string(),
                expected.escape_ascii().to_string(),
                "{} split at byte {cut}",
                stream.escape_ascii()
            );
        }
        assert_eq!(filtered(&stream.chunks(1).collect::<Vec<_>>()), expected);
    }

    #[test]
    fn a_write_is_taken_out_wherever_a_read_cuts_it() {
        assert_filtered(b"a\x1b]52;c;aGVsbG8=\x07b", b"a\x1b\\b");
        assert_filtered(b"a\x1b]52;c;aGVsbG8=\x1b\\b", b"a\x1b\\\x1b\\b");
    }

    #[test]
    fn a_write_goes_whatever_it_names_and_whatever_it_holds() {
        for write in [
            "52;;aGVsbG8=",
            "52;p;aGVsbG8=",
            "52;s;aGVsbG8=",
            "52;pc;aGVsbG8=",
            "52;c;",
            "52;c;not base64!",
            "52;c;?",
            "52;;",
            "52;",
        ] {
            assert_filtered(format!("a\x1b]{write}\x07b").as_bytes(), b"a\x1b\\b");
        }
    }

    #[test]
    fn a_write_that_is_cut_short_leaves_what_cut_it() {
        assert_filtered(b"a\x1b]52;c;aGVsbG8\x1b[31mred", b"a\x1b\\\x1b[31mred");
        assert_filtered(b"a\x1b]52;c;aGVsbG8\x18b", b"a\x1b\\\x18b");
        assert_filtered(
            b"\x1b]52;c;aGVs\x1b]52;c;bG8=\x07\x1b]0;title\x07",
            b"\x1b\\\x1b\\\x1b]0;title\x07",
        );
    }

    /// vte does not mind any of these.
    #[test]
    fn a_write_with_bytes_an_emulator_skips_goes_too() {
        assert_filtered(b"\x1b\x1b]52;c;eA==\x07b", b"\x1b\x1b\\b");
        assert_filtered(b"\x1b\x01\x7f\x80]52;c;eA==\x07b", b"\x1b\x01\x7f\x80\\b");
        assert_filtered(b"\x1b]\x015\n2\x00;c;eA==\x07b", b"\x1b\\b");
    }

    #[test]
    fn everything_else_is_left_as_it_came() {
        for stream in [
            &b"plain \xe5\xae\xbd text\r\n"[..],
            b"\x1b]0;title\x07\x1b]2;title\x1b\\",
            b"\x1b]5;0;red\x07\x1b]5522;type=read\x07\x1b]520;c;x\x07",
            b"\x1b]52\x07b",
            b"\x1b]5\x1b\\\x1b[1;52;5H]52;c;x",
            b"\x1b ]52;c;x\x07",
            b"\x1b]133;A\x07$ \x1b]133;B\x07",
            b"]52;c;x\x07",
        ] {
            assert_filtered(stream, stream);
        }
    }

    #[test]
    fn nothing_but_the_introducer_waits_for_the_next_read() {
        let mut filter = Osc52Filter::default();
        assert_eq!(filter.feed(b"text\x1b"), b"text\x1b");
        assert_eq!(filter.feed(b"[2"), b"[2");
        assert_eq!(filter.feed(b"J\x1b]5"), b"J\x1b");
        assert_eq!(filter.feed(b"22;"), b"]522;");
    }
}
