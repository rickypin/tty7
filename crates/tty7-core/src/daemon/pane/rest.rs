//! Stopping a pane's reader between two reads.
//!
//! A handoff writes down each pane's ring and then becomes another program,
//! which reads on from the terminal. What the reader took off the terminal in
//! between was in neither place: the ring had been copied, and the bytes were
//! gone from the terminal. So the readers are stopped first, where they have
//! nothing in hand, and until the exec what the panes' programs write waits in
//! their terminals, for whichever image reads next.
//!
//! A reader spends most of its time waiting for output. To be stopped there it
//! has to wait without taking anything: it waits until there is something to
//! read ([`await_output`]), and only then begins a read ([`ReaderRest::begin`]).
//! One that is waiting, for output or for a client that is slow to take it, is
//! at rest as it is, and needs no waking.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use crate::core::clipboard::ClipboardSniffer;
use crate::core::kitty_graphics::GraphicsSniffer;

/// What the reader passes the output through. Both keep back the start of a
/// sequence that is not all there yet, so this is where bytes can be that are
/// off the terminal and not in the ring.
#[derive(Default)]
pub(super) struct Intake {
    pub(super) clipboard: ClipboardSniffer,
    pub(super) graphics: GraphicsSniffer,
}

pub(super) struct ReaderRest {
    slot: Mutex<Slot>,
    changed: Condvar,
}

struct Slot {
    /// The reader is not to begin another read.
    held: bool,
    /// `None` while the reader is away with it on a read.
    intake: Option<Intake>,
}

impl ReaderRest {
    /// `local`: whether the pane's output starts out coming from a program on
    /// this machine ([`GraphicsSniffer::new_local`]).
    pub(super) fn new(local: bool) -> Self {
        Self {
            slot: Mutex::new(Slot {
                held: false,
                intake: Some(Intake {
                    clipboard: ClipboardSniffer::default(),
                    graphics: GraphicsSniffer::new_local(local),
                }),
            }),
            changed: Condvar::new(),
        }
    }

    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Begins a read, once nobody holds the reader. It is over, with all it
    /// took in the ring or kept back, when what this returns is dropped.
    pub(super) fn begin(&self) -> Reading<'_> {
        let mut slot = self
            .changed
            .wait_while(self.slot(), |slot| slot.held)
            .unwrap_or_else(PoisonError::into_inner);
        Reading {
            intake: slot.intake.take().unwrap_or_default(),
            rest: self,
        }
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(super) fn hold(self: &Arc<Self>) -> ReaderHold {
        self.slot().held = true;
        ReaderHold(self.clone())
    }

    /// What a reader at rest keeps back, as the program wrote it, for the next
    /// image to go on from. Of a sequence that was to be taken out of the
    /// output, an image or a clipboard write, that is only the opening: the
    /// sequence is lost, but what is still to come of it belongs to one, and
    /// is not shown as text.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(super) fn kept_back(&self) -> Vec<u8> {
        let slot = self.slot();
        let Some(intake) = &slot.intake else {
            return Vec::new();
        };
        // The clipboard's comes first off the terminal, and hands on to the
        // other: what it keeps back is the later of the two.
        let mut bytes = intake.graphics.kept_back();
        bytes.extend(intake.clipboard.kept_back());
        bytes
    }
}

/// The reader, busy with one read.
pub(super) struct Reading<'a> {
    pub(super) intake: Intake,
    rest: &'a ReaderRest,
}

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        let mut slot = self.rest.slot();
        slot.intake = Some(std::mem::take(&mut self.intake));
        if slot.held {
            self.rest.changed.notify_all();
        }
    }
}

/// Keeps a pane's reader from beginning another read until it is dropped.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) struct ReaderHold(Arc<ReaderRest>);

#[cfg_attr(not(unix), allow(dead_code))]
impl ReaderHold {
    /// Waits for the read the reader is busy with to be over, and says whether
    /// it was by `deadline`.
    pub(crate) fn at_rest_by(&self, deadline: Instant) -> bool {
        let left = deadline.saturating_duration_since(Instant::now());
        let (slot, _) = self
            .0
            .changed
            .wait_timeout_while(self.0.slot(), left, |slot| slot.intake.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        slot.intake.is_some()
    }
}

impl Drop for ReaderHold {
    fn drop(&mut self) {
        self.0.slot().held = false;
        self.0.changed.notify_all();
    }
}

/// Waits until there is something to read from `terminal`, its end included,
/// and takes nothing.
///
/// Where the system cannot tell, this returns at once, and the read does the
/// waiting. A handoff then finds the reader busy with it, and loses what it
/// reads next, as any did before readers were stopped.
#[cfg(unix)]
pub(super) fn await_output(terminal: &std::os::fd::OwnedFd) {
    use std::os::fd::AsRawFd as _;

    // Not `libc::poll`, which macOS does not have for terminals.
    let mut asked = [filedescriptor::pollfd {
        fd: terminal.as_raw_fd(),
        events: filedescriptor::POLLIN,
        revents: 0,
    }];
    while let Err(filedescriptor::Error::Poll(e)) = filedescriptor::poll(&mut asked, None)
        && e.kind() == std::io::ErrorKind::Interrupted
    {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::clipboard;
    use crate::core::kitty_graphics::{Segment, Sniffed};
    use std::time::Duration;

    /// What of `raw` goes on to the ring, and then what is kept back.
    fn taken_in(raw: &[u8]) -> Vec<u8> {
        let rest = ReaderRest::new(true);
        let mut reading = rest.begin();
        let Intake {
            clipboard,
            graphics,
        } = &mut reading.intake;
        let mut out = Vec::new();
        let mut on = |bytes: &[u8]| match graphics.sniff(bytes) {
            Sniffed::Plain(bytes) => out.extend_from_slice(bytes),
            Sniffed::Segments(segments) => {
                for segment in segments {
                    if let Segment::Output(bytes) = segment {
                        out.extend(bytes);
                    }
                }
            }
        };
        match clipboard.sniff(raw) {
            clipboard::Sniffed::Plain(bytes) => on(bytes),
            clipboard::Sniffed::Segments(segments) => {
                for segment in segments {
                    if let clipboard::Segment::Output(bytes) = segment {
                        on(&bytes);
                    }
                }
            }
        }
        assert_eq!(rest.kept_back(), b"", "asked of a reader that is away");
        drop(reading);
        out.extend(rest.kept_back());
        out
    }

    #[test]
    fn what_is_kept_back_is_what_the_output_lacks() {
        // Each begins as something that is taken out of the output, and is not.
        for raw in [
            b"a\x1b[31mb".as_slice(),
            b"a\x1b[?5522$qb",
            b"a\x1b]0;title\x07b",
            b"a\x1b]552;x\x1b\\b",
            b"a\x1b]55\x1b[1mb",
            b"a\x1b\x1b_other\x1b\\b",
            b"a\x1b_x\x1b\x1bb",
        ] {
            for cut in 0..=raw.len() {
                assert_eq!(
                    taken_in(&raw[..cut]).escape_ascii().to_string(),
                    raw[..cut].escape_ascii().to_string()
                );
            }
        }
    }

    #[test]
    fn a_sequence_taken_out_of_the_output_keeps_back_its_opening() {
        let after = |raw: &[u8]| taken_in(raw).escape_ascii().to_string();
        assert_eq!(after(b"a\x1b_Gf=32;AAAA"), r"a\x1b_G");
        assert_eq!(after(b"a\x1b_Gf=32;AAAA\x1b"), r"a\x1b_G\x1b");
        assert_eq!(after(b"a\x1b_Gf=32;AAAA\x1b\\b"), "ab");
        assert_eq!(after(b"a\x1b]5522;type=write;AAAA"), r"a\x1b]5522;");
        assert_eq!(after(b"a\x1b]5522;type=write;AAAA\x1b"), r"a\x1b]5522;\x1b");
        let mut long = b"a\x1b]5522;type=write;".to_vec();
        long.resize(10_000, b'A');
        assert_eq!(after(&long), r"a\x1b]5522;");
        long.push(0x1b);
        assert_eq!(after(&long), r"a\x1b]5522;\x1b");
    }

    #[test]
    fn a_hold_waits_for_the_read_and_lets_none_begin() {
        let rest = Arc::new(ReaderRest::new(true));
        let reading = rest.begin();
        let hold = rest.hold();
        assert!(!hold.at_rest_by(Instant::now() + Duration::from_millis(20)));

        let next = std::thread::spawn({
            let rest = rest.clone();
            move || drop(rest.begin())
        });
        let began = Instant::now();
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| hold.at_rest_by(began + Duration::from_secs(60)));
            std::thread::sleep(Duration::from_millis(100));
            drop(reading);
            assert!(waiting.join().unwrap());
        });
        assert!(began.elapsed() < Duration::from_secs(30), "not told");
        std::thread::sleep(Duration::from_millis(50));
        assert!(!next.is_finished(), "a read began while the reader is held");
        drop(hold);
        next.join().unwrap();
    }
}
