//! Output that was cut in the middle of a character.

/// Splits `bytes` after what may be the rest of a character that began in the
/// output before them. The emulator has to be given the two parts one after the
/// other, each in an `advance` of its own.
///
/// A pane's output is cut wherever a read ends, and vte is meant to carry the
/// start of a character over to the next call. But 0.15.0 looks at four bytes
/// to complete it, and when these hold a second whole character and the start
/// of a third, it takes the second as read and never prints it: `é` in two
/// parts and then `\né` loses the line feed. Given only what a character can
/// still be waiting for, it has nothing else to lose.
///
/// Fixed in vte after 0.15.0 ("Fix partial utf8 parsing"); this can go with the
/// release that has it.
pub fn split_char_rest(bytes: &[u8]) -> (&[u8], &[u8]) {
    let goes_on = |byte: &&u8| **byte & 0xc0 == 0x80;
    bytes.split_at(bytes.iter().take(3).take_while(goes_on).count())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_can_belong_to_a_character_before_is_split_off() {
        let rest = |bytes: &'static [u8]| split_char_rest(bytes).0.len();
        assert_eq!(rest(b""), 0);
        assert_eq!(rest(b"plain"), 0);
        assert_eq!(rest("é".as_bytes()), 0);
        assert_eq!(rest(&"é\né".as_bytes()[1..]), 1);
        assert_eq!(rest(&"宽".as_bytes()[1..]), 2);
        assert_eq!(rest(&"🗂 x".as_bytes()[1..]), 3);
        assert_eq!(rest(b"\x80\x80\x80\x80"), 3);
        assert_eq!(
            split_char_rest(b"\xa9\n\xc3"),
            (&b"\xa9"[..], &b"\n\xc3"[..])
        );
    }
}
