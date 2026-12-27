//! A pane's input side: the one thread that writes to its pty (or channel).
//!
//! A write to a pty blocks once the program on the other end stops reading and
//! the kernel's buffer is full. Every writer used to take the same lock and
//! write in place, so one blocked write held up all the others: a large paste
//! into a program that was not reading stopped the reader thread the moment
//! that program asked a question (a graphics query, an OSC 5522 clipboard
//! request, a device-attributes query), because the reader writes the answer.
//! The reader then stopped reading, the program stopped on its next write of
//! output, and the pane froze. The controller's connection, which wrote its
//! keystrokes in its read loop, stopped taking resizes and kills with it.
//!
//! Now only this thread writes. Everyone else queues and goes on:
//!
//! - input from a client is a job, written in order, [`CHUNK`] bytes at a
//!   time;
//! - an answer the reader owes the program is a reply, written between two
//!   jobs, never inside one, so it cannot land in the middle of a paste;
//! - a client that wants to know how its input went waits on its job, and gives
//!   up when no write of any input has finished for a while ([`STALL`]): the
//!   rest of its input is dropped and the error says how much went in. A
//!   bracketed paste cut short this way is still closed, so the program does
//!   not take what is typed next as more of the paste.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::core::paste::{END as PASTE_END, START as PASTE_START};

/// How much one `write` is handed. A pty write blocks until all of it is in,
/// and how much of a blocked write went in is not reported, so this is also
/// how far a failed write's report can be off.
pub(super) const CHUNK: usize = 4096;

/// How long a waiting client waits for a write of any input to finish before
/// it is told its input is not going in. A write finishes once the pane has
/// taken all of its [`CHUNK`], so a pane that takes less than that in this
/// time counts as stalled, even if it takes a little. Measured on the pane,
/// not the job: input queued behind a large paste that the program is reading
/// is not stalled.
pub(super) const STALL: Duration = Duration::from_secs(5);

/// Input queued and not yet written, across every job. A job that would go
/// past it is refused, unless no other input is waiting or being written: one
/// input larger than this is still taken on its own.
pub(super) const MAX_PENDING: usize = 16 << 20;

/// Replies queued and not yet written, the batch being written included. A
/// program that keeps asking without reading the answers gets nothing useful
/// from more of them.
pub(super) const MAX_REPLIES: usize = 64 << 10;

/// How often a waiting client looks at the pane's progress when its own job
/// has not moved.
const WAIT_TICK: Duration = Duration::from_millis(250);

/// A handle on a pane's input. Clones share the one writer thread, which ends
/// once the last handle is dropped or [`Self::close`] is called.
#[derive(Clone)]
pub(super) struct PaneInput(Arc<Handle>);

struct Handle {
    shared: Arc<Shared>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.shared.close();
    }
}

struct Shared {
    /// Locked by the writer thread whenever it writes or flushes, and by the
    /// test hooks that swap or poison it.
    writer: Mutex<Box<dyn Write + Send>>,
    queue: Mutex<Queue>,
    /// Work was queued, or the input was closed.
    work: Condvar,
    /// The writer thread has nothing left to do.
    idle: Condvar,
    /// Bytes ever written, by any job: the pane's progress, which a waiting
    /// client reads to tell a pane that is busy with earlier input from one
    /// that is taking nothing.
    typed: AtomicU64,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Arc<Job>>,
    replies: VecDeque<Vec<u8>>,
    /// Bytes of the replies queued and of the batch being written.
    reply_bytes: usize,
    /// Replies dropped since a batch was last written, for one log line per
    /// episode rather than one per reply.
    replies_dropped: usize,
    /// Bytes of input queued and not yet finished, the job being written
    /// included.
    pending: usize,
    closed: Option<Shut>,
    busy: bool,
}

/// Why a pane's input takes nothing more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shut {
    /// The pane ended.
    Ended,
    /// The writer thread could not be started, or stopped on a panic.
    NoWriter,
}

impl Shut {
    /// What input offered afterwards is told.
    fn refusal(self) -> &'static str {
        match self {
            Shut::Ended => "the pane has ended",
            Shut::NoWriter => "the pane's input thread is not running",
        }
    }

    /// What input that was still waiting is told.
    fn dropped(self) -> &'static str {
        match self {
            Shut::Ended => "the pane ended first",
            Shut::NoWriter => "the pane's input thread stopped",
        }
    }
}

/// Whether an input is still to go in, asked on the writer thread when its turn
/// has come, before any of it is written. An error says why it is not.
pub(super) type Gate = Box<dyn Fn() -> Result<(), String> + Send + Sync>;

/// Input that did not go in as a whole.
#[derive(Debug)]
pub struct NotWritten {
    pub error: std::io::Error,
    /// None of it went in, and none will.
    pub untouched: bool,
}

struct Job {
    bytes: Vec<u8>,
    gate: Option<Gate>,
    /// Whether this input is an interrupt key for the pane's agent, to be
    /// acted on once it is written.
    interrupt: bool,
    progress: Mutex<Progress>,
    changed: Condvar,
}

#[derive(Default)]
struct Progress {
    written: usize,
    /// Handed to a `write` that has not returned yet: anywhere from none of it
    /// to all of it is already in.
    in_flight: usize,
    /// The waiting client gave up: write no more of it.
    cancelled: bool,
    end: Option<End>,
}

#[derive(Clone, Debug)]
enum End {
    Written,
    Failed(String),
    /// Not written in full, for a reason other than the write failing: the
    /// pane ended, or the client gave up.
    Dropped(String),
    /// Its [`Gate`] said no.
    Withheld(String),
}

impl PaneInput {
    /// Start the writer thread for `writer`. `on_interrupt` runs on that
    /// thread once an input marked as an interrupt has been written in full.
    pub(super) fn start(
        writer: Box<dyn Write + Send>,
        on_interrupt: impl Fn() + Send + 'static,
    ) -> PaneInput {
        let shared = Arc::new(Shared {
            writer: Mutex::new(writer),
            queue: Mutex::new(Queue::default()),
            work: Condvar::new(),
            idle: Condvar::new(),
            typed: AtomicU64::new(0),
        });
        let thread = StopOnPanic(shared.clone());
        let spawned = std::thread::Builder::new()
            .name("tty7-daemon-pane-writer".to_string())
            .spawn(move || {
                crate::core::threads::promote_to_user_interactive();
                thread.0.run(on_interrupt)
            });
        if let Err(e) = spawned {
            // Nothing will write: say so to everyone who asks, rather than
            // queueing input that never goes anywhere.
            log::warn!("could not start a pane's input thread: {e}");
            shared.shut(Shut::NoWriter);
        }
        PaneInput(Arc::new(Handle { shared }))
    }

    /// Queue `bytes` and return. An error is input refused outright: the pane
    /// has ended, its input thread is not running, or too much earlier input
    /// is still waiting.
    pub(super) fn queue(&self, bytes: &[u8], interrupt: bool) -> std::io::Result<()> {
        self.0.shared.enqueue(bytes, interrupt, None).map(|_| ())
    }

    /// Queue `bytes` and wait until they are written. Gives up once no write
    /// of any input has finished for `stall` (see [`STALL`]); the rest of the
    /// input is then dropped, and the error says how much of it went in.
    pub(super) fn write(
        &self,
        bytes: &[u8],
        interrupt: bool,
        stall: Duration,
    ) -> std::io::Result<()> {
        self.write_if(bytes, interrupt, stall, None)
            .map_err(|e| e.error)
    }

    /// [`Self::write`], if `gate` lets it in.
    pub(super) fn write_if(
        &self,
        bytes: &[u8],
        interrupt: bool,
        stall: Duration,
        gate: Option<Gate>,
    ) -> Result<(), NotWritten> {
        let not_written = |written: usize, in_flight: usize, total: usize, why: &str| NotWritten {
            error: std::io::Error::other(went_in(written, in_flight, total, why)),
            untouched: written + in_flight == 0,
        };
        let shared = &self.0.shared;
        let job = shared
            .enqueue(bytes, interrupt, gate)
            .map_err(|error| NotWritten {
                error,
                untouched: true,
            })?;
        let total = job.bytes.len();
        let mut progress = lock(&job.progress);
        let mut seen = shared.typed.load(Ordering::SeqCst);
        let mut moved = Instant::now();
        loop {
            match &progress.end {
                Some(End::Written) => return Ok(()),
                // How much of the write that failed went in is not known.
                Some(End::Failed(e)) => {
                    return Err(NotWritten {
                        untouched: false,
                        ..not_written(progress.written, progress.in_flight, total, e)
                    });
                }
                Some(End::Dropped(why)) => {
                    return Err(not_written(
                        progress.written,
                        progress.in_flight,
                        total,
                        why,
                    ));
                }
                Some(End::Withheld(why)) => {
                    return Err(NotWritten {
                        error: std::io::Error::other(why.clone()),
                        untouched: true,
                    });
                }
                None => {}
            }
            let typed = shared.typed.load(Ordering::SeqCst);
            if typed != seen {
                seen = typed;
                moved = Instant::now();
            }
            // A writer thread that stopped on a panic will never finish this.
            if lock(&shared.queue).closed == Some(Shut::NoWriter) {
                return Err(not_written(
                    progress.written,
                    progress.in_flight,
                    total,
                    Shut::NoWriter.dropped(),
                ));
            }
            let still = moved.elapsed();
            if still >= stall {
                progress.cancelled = true;
                let (written, in_flight) = (progress.written, progress.in_flight);
                drop(progress);
                shared.withdraw(&job);
                // What the writer thread still writes: the end of a paste it
                // has started, so the paste is closed (see `write_job`).
                let gone = written + in_flight;
                let end = job.paste_end();
                let closing = if end > 0 && gone > 0 {
                    total - gone.max(total - end)
                } else {
                    0
                };
                return Err(not_written(
                    written,
                    in_flight,
                    total,
                    &stalled(stall, total - gone - closing, closing > 0),
                ));
            }
            let wait = (stall - still).min(WAIT_TICK);
            progress = job
                .changed
                .wait_timeout(progress, wait)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
    }

    /// Queue an answer the program asked for, to be written between two
    /// inputs. Never waits.
    pub(super) fn reply(&self, bytes: &[u8]) {
        self.0.shared.reply(bytes);
    }

    /// Take no more input, drop what is queued, and let the writer thread
    /// end once it is back from the write it is in, if any.
    pub(super) fn close(&self) {
        self.0.shared.close();
    }

    /// Swaps the writer, as a pty whose other end has gone would refuse every
    /// write. The old one is forgotten, not dropped: a pty's writer types an
    /// end of file into the pane when it is dropped.
    #[cfg(all(test, unix))]
    pub(super) fn replace_writer_for_test(&self, writer: Box<dyn Write + Send>) {
        let mut held = self
            .0
            .shared
            .writer
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::forget(std::mem::replace(&mut *held, writer));
    }

    /// Poisons the writer's lock, as a panic while writing would.
    #[cfg(all(test, unix))]
    pub(super) fn poison_for_test(&self) {
        let shared = self.0.shared.clone();
        let _ = std::thread::spawn(move || {
            let _held = shared.writer.lock();
            panic!("a pane's input panicking with its lock held");
        })
        .join();
        assert!(self.0.shared.writer.is_poisoned());
    }

    /// Wait until everything queued has been written, or `timeout` passes.
    #[cfg(test)]
    pub(super) fn settle(&self, timeout: Duration) -> bool {
        let shared = &self.0.shared;
        let deadline = Instant::now() + timeout;
        let mut q = lock(&shared.queue);
        loop {
            if !q.busy && q.jobs.is_empty() && q.replies.is_empty() {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            q = shared
                .idle
                .wait_timeout(q, left)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
    }
}

/// Why a client stopped waiting, and what became of the input it gave up on:
/// `dropped` bytes, past what was written or being written, are never written.
/// When the input was a paste the writer had started, the bytes that end it
/// still go in, and are not among them.
fn stalled(stall: Duration, dropped: usize, closes_paste: bool) -> String {
    let mut why = format!(
        "the pane took less than {} KiB in {} s",
        CHUNK / 1024,
        stall.as_secs_f32()
    );
    if dropped > 0 && closes_paste {
        why.push_str(&format!(
            ", so the {dropped} before the end of the paste were dropped"
        ));
    } else if dropped > 0 {
        why.push_str(&format!(", so the last {dropped} were dropped"));
    }
    why
}

/// What went in of an input that did not go in whole, and why.
fn went_in(written: usize, in_flight: usize, total: usize, why: &str) -> String {
    if in_flight == 0 {
        format!("{written} of {total} bytes went in; {why}")
    } else {
        format!(
            "{written} to {} of {total} bytes went in; {why}",
            written + in_flight
        )
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing here panics while holding these locks; a poisoned one still
    // holds consistent counts.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn enqueue(
        &self,
        bytes: &[u8],
        interrupt: bool,
        gate: Option<Gate>,
    ) -> std::io::Result<Arc<Job>> {
        // Asked before the copy too, so input refused is not copied first.
        Self::admit(&lock(&self.queue), bytes.len())?;
        let job = Arc::new(Job {
            bytes: bytes.to_vec(),
            gate,
            interrupt,
            progress: Mutex::new(Progress::default()),
            changed: Condvar::new(),
        });
        let mut q = lock(&self.queue);
        Self::admit(&q, bytes.len())?;
        q.pending += bytes.len();
        q.jobs.push_back(job.clone());
        drop(q);
        self.work.notify_one();
        Ok(job)
    }

    /// Whether `len` more bytes of input may be queued.
    fn admit(q: &Queue, len: usize) -> std::io::Result<()> {
        if let Some(shut) = q.closed {
            return Err(std::io::Error::other(shut.refusal()));
        }
        if q.pending > 0 && q.pending.saturating_add(len) > MAX_PENDING {
            return Err(std::io::Error::other(format!(
                "{} bytes of earlier input are still waiting to go in",
                q.pending
            )));
        }
        Ok(())
    }

    /// Take a job its client gave up on out of the queue, if the writer has
    /// not started on it. One it has started stops at its next chunk.
    fn withdraw(&self, job: &Arc<Job>) {
        let mut q = lock(&self.queue);
        let before = q.jobs.len();
        q.jobs.retain(|j| !Arc::ptr_eq(j, job));
        if q.jobs.len() != before {
            q.pending -= job.bytes.len();
        }
    }

    fn reply(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut q = lock(&self.queue);
        if q.closed.is_some() {
            return;
        }
        if q.reply_bytes + bytes.len() > MAX_REPLIES {
            q.replies_dropped += 1;
            let first = q.replies_dropped == 1;
            // Logged with the queue unlocked: a log that is slow to write
            // must not hold up the pane's input.
            drop(q);
            if first {
                log::warn!(
                    "a pane's program is not reading the answers to its queries; \
                     dropping answers until it does"
                );
            }
            return;
        }
        q.reply_bytes += bytes.len();
        q.replies.push_back(bytes.to_vec());
        drop(q);
        self.work.notify_one();
    }

    fn close(&self) {
        self.shut(Shut::Ended);
    }

    /// Take no more input, and answer what is queued as dropped.
    fn shut(&self, shut: Shut) {
        let dropped: Vec<Arc<Job>> = {
            let mut q = lock(&self.queue);
            if q.closed.is_some() {
                return;
            }
            q.closed = Some(shut);
            // A batch being written keeps its count until it is: the writer
            // thread takes it off then.
            let cleared: usize = q.replies.drain(..).map(|r| r.len()).sum();
            q.reply_bytes -= cleared;
            let jobs: Vec<_> = q.jobs.drain(..).collect();
            for job in &jobs {
                q.pending -= job.bytes.len();
            }
            jobs
        };
        self.work.notify_all();
        self.idle.notify_all();
        for job in dropped {
            job.finish(End::Dropped(shut.dropped().to_string()));
        }
    }

    fn run(&self, on_interrupt: impl Fn()) {
        enum Work {
            Replies(Vec<Vec<u8>>),
            Job(Arc<Job>),
        }
        // Whether the last work was replies: input waiting then goes next, so
        // a program that keeps asking cannot hold its input up for good.
        let mut answered = false;
        loop {
            let work = {
                let mut q = lock(&self.queue);
                loop {
                    if q.closed.is_some() {
                        q.busy = false;
                        drop(q);
                        self.idle.notify_all();
                        return;
                    }
                    if !q.replies.is_empty() && (!answered || q.jobs.is_empty()) {
                        q.busy = true;
                        break Work::Replies(q.replies.drain(..).collect());
                    }
                    if let Some(job) = q.jobs.pop_front() {
                        q.busy = true;
                        break Work::Job(job);
                    }
                    q.busy = false;
                    self.idle.notify_all();
                    q = self.work.wait(q).unwrap_or_else(|e| e.into_inner());
                }
            };
            match work {
                Work::Replies(replies) => {
                    answered = true;
                    let bytes: usize = replies.iter().map(|r| r.len()).sum();
                    if let Ok(mut writer) = self.writer.lock() {
                        for reply in replies {
                            if writer.write_all(&reply).is_err() {
                                break;
                            }
                        }
                        let _ = writer.flush();
                    }
                    let mut q = lock(&self.queue);
                    q.reply_bytes -= bytes;
                    q.replies_dropped = 0;
                }
                Work::Job(job) => {
                    answered = false;
                    let end = self.write_job(&job);
                    lock(&self.queue).pending -= job.bytes.len();
                    if let End::Failed(e) = &end {
                        log::debug!("a pane's input was not written: {e}");
                    }
                    // Armed before the waiting client is answered, so the
                    // interrupt is pending by the time it hears the key went in.
                    if matches!(end, End::Written) && job.interrupt {
                        on_interrupt();
                    }
                    job.finish(end);
                }
            }
        }
    }

    fn write_job(&self, job: &Job) -> End {
        if let Some(gate) = &job.gate
            && let Err(why) = gate()
        {
            return End::Withheld(why);
        }
        let total = job.bytes.len();
        let mut offset = 0;
        loop {
            let chunk = {
                let mut progress = lock(&job.progress);
                if progress.cancelled {
                    drop(progress);
                    // A paste already started is closed, or the program would
                    // take everything typed after it as more of the paste.
                    let end = job.paste_end();
                    if end > 0 && offset > 0 {
                        self.write_rest(job, offset.max(total - end));
                    }
                    return End::Dropped("its client gave up waiting".to_string());
                }
                if offset == total {
                    break;
                }
                if lock(&self.queue).closed.is_some() {
                    return End::Dropped(Shut::Ended.dropped().to_string());
                }
                let chunk = (total - offset).min(CHUNK);
                progress.in_flight = chunk;
                chunk
            };
            let wrote = match self.writer.lock() {
                Ok(mut writer) => writer.write(&job.bytes[offset..offset + chunk]),
                Err(_) => Err(std::io::Error::other(POISONED)),
            };
            let mut progress = lock(&job.progress);
            progress.in_flight = 0;
            match wrote {
                Ok(0) => return End::Failed("the pane's input took nothing".to_string()),
                Ok(n) => {
                    offset += n;
                    progress.written = offset;
                    self.typed.fetch_add(n as u64, Ordering::SeqCst);
                    drop(progress);
                    job.changed.notify_all();
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return End::Failed(e.to_string()),
            }
        }
        match self.writer.lock() {
            Ok(mut writer) => match writer.flush() {
                Ok(()) => End::Written,
                Err(e) => End::Failed(e.to_string()),
            },
            Err(_) => End::Failed(POISONED.to_string()),
        }
    }

    /// Write `job`'s bytes from `from` to its end, unless the pane has ended.
    fn write_rest(&self, job: &Job, from: usize) {
        if lock(&self.queue).closed.is_some() {
            return;
        }
        let Ok(mut writer) = self.writer.lock() else {
            return;
        };
        if writer.write_all(&job.bytes[from..]).is_ok() {
            let _ = writer.flush();
            self.typed
                .fetch_add((job.bytes.len() - from) as u64, Ordering::SeqCst);
        }
    }
}

const POISONED: &str = "a panic in one of the pane's threads poisoned a lock its input needs";

/// Held by the writer thread: should it panic, the input is shut, so input is
/// refused and waiting clients are answered rather than left queueing for
/// nothing.
struct StopOnPanic(Arc<Shared>);

impl Drop for StopOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            log::error!("a pane's input thread stopped on a panic");
            self.0.shut(Shut::NoWriter);
        }
    }
}

impl Job {
    /// How many bytes at its end close this input, if it is a bracketed
    /// paste; else 0.
    fn paste_end(&self) -> usize {
        let b = &self.bytes;
        if b.len() >= PASTE_START.len() + PASTE_END.len()
            && b.starts_with(PASTE_START)
            && b.ends_with(PASTE_END)
        {
            PASTE_END.len()
        } else {
            0
        }
    }

    fn finish(&self, end: End) {
        let mut progress = lock(&self.progress);
        if progress.end.is_none() {
            progress.end = Some(end);
        }
        drop(progress);
        self.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A writer that takes at most `room` bytes in all, then blocks until
    /// more room is given — a pty whose program has stopped reading.
    #[derive(Clone)]
    struct Pipe(Arc<(Mutex<PipeState>, Condvar)>);

    #[derive(Default)]
    struct PipeState {
        room: usize,
        taken: Vec<u8>,
        writes: usize,
        fail: bool,
    }

    impl Pipe {
        fn new(room: usize) -> Pipe {
            Pipe(Arc::new((
                Mutex::new(PipeState {
                    room,
                    ..Default::default()
                }),
                Condvar::new(),
            )))
        }
        fn give(&self, more: usize) {
            self.0.0.lock().unwrap().room += more;
            self.0.1.notify_all();
        }
        fn fail(&self) {
            self.0.0.lock().unwrap().fail = true;
            self.0.1.notify_all();
        }
        fn taken(&self) -> Vec<u8> {
            self.0.0.lock().unwrap().taken.clone()
        }
    }

    impl Write for Pipe {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let (state, cv) = &*self.0;
            let mut st = state.lock().unwrap();
            // Blocks until all of `buf` fits, as a blocking pty write does.
            loop {
                if st.fail {
                    return Err(std::io::Error::other("refused"));
                }
                if st.room >= buf.len() {
                    break;
                }
                st = cv.wait(st).unwrap();
            }
            st.room -= buf.len();
            st.taken.extend_from_slice(buf);
            st.writes += 1;
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    const SHORT: Duration = Duration::from_millis(300);

    #[test]
    fn input_that_fits_is_written_and_acknowledged() {
        let pipe = Pipe::new(1 << 20);
        let input = PaneInput::start(Box::new(pipe.clone()), || {});
        let bytes = vec![b'a'; 3 * CHUNK + 5];
        input.write(&bytes, false, SHORT).expect("written");
        assert_eq!(pipe.taken(), bytes);
        assert_eq!(pipe.0.0.lock().unwrap().writes, 4, "in chunks of CHUNK");
    }

    /// Asked when the input would go in, not when it was handed over: what is
    /// true then can be over by the time the input ahead of it is through.
    #[test]
    fn a_gate_is_asked_when_the_turn_of_its_input_has_come() {
        let pipe = Pipe::new(0);
        let input = PaneInput::start(Box::new(pipe.clone()), || {});
        let until = |waiting: usize| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while lock(&input.0.shared.queue).jobs.len() != waiting {
                assert!(Instant::now() < deadline, "never {waiting} in line");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        input.queue(b"first", false).expect("queued");
        until(0);
        let open = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let gate = |open: &Arc<std::sync::atomic::AtomicBool>| -> Option<Gate> {
            let open = open.clone();
            Some(Box::new(move || {
                open.load(Ordering::SeqCst)
                    .then_some(())
                    .ok_or_else(|| "it is shut".to_string())
            }))
        };
        let waiting = {
            let (input, gate) = (input.clone(), gate(&open));
            std::thread::spawn(move || input.write_if(b"second", false, SHORT * 200, gate))
        };
        until(1);
        open.store(false, Ordering::SeqCst);
        pipe.give(1 << 20);
        let refused = waiting.join().unwrap().expect_err("withheld");
        assert!(refused.untouched);
        assert_eq!(refused.error.to_string(), "it is shut");

        // What comes behind it is not held up.
        open.store(true, Ordering::SeqCst);
        input
            .write_if(b"third", false, SHORT, gate(&open))
            .expect("let in");
        assert_eq!(pipe.taken(), b"firstthird");
        assert_eq!(lock(&input.0.shared.queue).pending, 0);
    }

    #[test]
    fn input_that_went_in_in_part_is_not_untouched() {
        let pipe = Pipe::new(CHUNK);
        let input = PaneInput::start(Box::new(pipe.clone()), || {});
        let part = input
            .write_if(&vec![b'x'; 3 * CHUNK], false, SHORT, None)
            .expect_err("stalled");
        assert!(!part.untouched, "{}", part.error);
        // Behind the piece that still hangs, nothing of this one is written,
        // also once there is room.
        let none = input
            .write_if(b"y", false, SHORT, None)
            .expect_err("stalled");
        assert!(none.untouched, "{}", none.error);
        pipe.give(1 << 20);
        assert!(input.settle(Duration::from_secs(5)));
        assert!(!pipe.taken().contains(&b'y'));
        input.close();
        let late = input
            .write_if(b"z", false, SHORT, None)
            .expect_err("closed");
        assert!(late.untouched, "{}", late.error);
    }

    /// A write that hangs goes in once there is room, however long after the
    /// client was told that it gave up.
    #[test]
    fn input_whose_first_piece_hangs_is_not_untouched() {
        let pipe = Pipe::new(0);
        let input = PaneInput::start(Box::new(pipe.clone()), || {});
        // Longer than the writer thread takes to get to it on a busy machine.
        let hung = input
            .write_if(b"text", false, SHORT * 6, None)
            .expect_err("stalled");
        assert!(!hung.untouched, "{}", hung.error);
        pipe.give(1 << 20);
        assert!(input.settle(Duration::from_secs(5)));
        assert_eq!(pipe.taken(), b"text");
    }

    #[test]
    fn a_pane_that_takes_nothing_gets_its_input_dropped_with_a_count() {
        let pipe = Pipe::new(2 * CHUNK);
        let input = PaneInput::start(Box::new(pipe.clone()), || {});
        let started = Instant::now();
        let err = input
            .write(&vec![b'x'; 10 * CHUNK], false, SHORT)
            .expect_err("stalled");
        assert!(started.elapsed() < SHORT * 4, "gave up in time");
        let msg = err.to_string();
        assert!(
            msg.contains(&format!(
                "{} to {} of {} bytes went in",
                2 * CHUNK,
                3 * CHUNK,
                10 * CHUNK
            )),
            "{msg}"
        );
        assert!(msg.contains("took less than 4 KiB in"), "{msg}");
        assert!(
            msg.contains(&format!("the last {} were dropped", 7 * CHUNK)),
            "{msg}"
        );
        // The program starts reading again: the chunk that was in flight goes
        // in, and nothing after it.
        pipe.give(1 << 20);
        assert!(input.settle(Duration::from_secs(5)));
        assert_eq!(pipe.taken().len(), 3 * CHUNK);
    }

    #[test]
    fn a_paste_given_up_on_is_still_closed() {
        let pipe = Pipe::new(2 * CHUNK);
        let input = PaneInput::start(Box::new(pipe.clone()), || {});
        let mut paste = PASTE_START.to_vec();
        paste.extend(vec![b'x'; 10 * CHUNK]);
        paste.extend_from_slice(PASTE_END);
        let total = paste.len();
        let msg = input
            .write(&paste, false, SHORT)
            .expect_err("stalled")
            .to_string();
        let dropped = total - 3 * CHUNK - PASTE_END.len();
        assert!(
            msg.contains(&format!(
                "{} to {} of {total} bytes went in",
                2 * CHUNK,
                3 * CHUNK
            )),
            "{msg}"
        );
        assert!(
            msg.contains(&format!(
                "the {dropped} before the end of the paste were dropped"
            )),
            "{msg}"
        );
        pipe.give(1 << 20);
        assert!(input.settle(Duration::from_secs(5)));
        let taken = pipe.taken();
        assert_eq!(taken.len(), 3 * CHUNK + PASTE_END.len());
        assert!(taken.ends_with(PASTE_END), "the paste is closed");
    }

    #[test]
    fn a_paste_given_up_on_before_it_started_is_not_closed() {
        let pipe = Pipe::new(0);
        let input = PaneInput::start(Box::new(pipe.clone()), || {});
        input.queue(&vec![b'a'; CHUNK], false).unwrap();
        let mut paste = PASTE_START.to_vec();
        paste.extend_from_slice(b"text");
        paste.extend_from_slice(PASTE_END);
        let msg = input
            .write(&paste, false, SHORT)
            .expect_err("stalled behind the first")
            .to_string();
        assert!(msg.contains("so the last 16 were dropped"), "{msg}");
        pipe.give(1 << 20);
        assert!(input.settle(Duration::from_secs(5)));
        assert_eq!(pipe.taken(), vec![b'a'; CHUNK]);
    }

    #[test]
    fn input_waiting_goes_ahead_of_answers_asked_for_meanwhile() {
        let pipe = Pipe::new(0);
        let input = PaneInput::start(Box::new(pipe.clone()), || {});
        input.reply(b"<1>");
        // The writer has taken the first answer and is stuck writing it.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !lock(&input.0.shared.queue).replies.is_empty() {
            assert!(
                Instant::now() < deadline,
                "the writer never took the answer"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        input.queue(b"input", false).unwrap();
        input.reply(b"<2>");
        pipe.give(1 << 20);
        assert!(input.settle(Duration::from_secs(5)));
        assert_eq!(pipe.taken(), b"<1>input<2>");
    }

    #[test]
    fn answers_being_written_count_against_the_limit() {
        let pipe = Pipe::new(0);
        let input = PaneInput::start(Box::new(pipe.clone()), || {});
        input.reply(&vec![b'r'; MAX_REPLIES]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !lock(&input.0.shared.queue).replies.is_empty() {
            assert!(
                Instant::now() < deadline,
                "the writer never took the answer"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        input.reply(b"more");
        pipe.give(1 << 20);
        assert!(input.settle(Duration::from_secs(5)));
        assert_eq!(
            pipe.taken().len(),
            MAX_REPLIES,
            "the second answer was dropped"
        );
        // Once written, there is room again.
        input.reply(b"later");
        assert!(input.settle(Duration::from_secs(5)));
        assert!(pipe.taken().ends_with(b"later"));
    }

    #[test]
    fn a_writer_thread_that_panics_answers_and_refuses_input() {
        struct Panicking;
        impl Write for Panicking {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                panic!("a writer that panics");
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let input = PaneInput::start(Box::new(Panicking), || {});
        let started = Instant::now();
        let err = input
            .write(b"x", false, Duration::from_secs(30))
            .expect_err("the writer stopped");
        assert!(err.to_string().contains("input thread stopped"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
        let err = input.queue(b"y", false).expect_err("refused");
        assert!(
            err.to_string().contains("input thread is not running"),
            "{err}"
        );
    }

    #[test]
    fn a_slow_reader_is_not_a_stalled_one() {
        let pipe = Pipe::new(0);
        let input = PaneInput::start(Box::new(pipe.clone()), || {});
        let feeder = {
            let pipe = pipe.clone();
            std::thread::spawn(move || {
                for _ in 0..12 {
                    std::thread::sleep(SHORT / 3);
                    pipe.give(CHUNK);
                }
            })
        };
        input
            .write(&vec![b's'; 12 * CHUNK], false, SHORT)
            .expect("slow but steady is written whole");
        feeder.join().unwrap();
    }

    #[test]
    fn input_behind_a_paste_the_program_is_reading_is_not_stalled() {
        let pipe = Pipe::new(0);
        let input = PaneInput::start(Box::new(pipe.clone()), || {});
        input.queue(&vec![b'p'; 12 * CHUNK], false).unwrap();
        let feeder = {
            let pipe = pipe.clone();
            std::thread::spawn(move || {
                for _ in 0..14 {
                    std::thread::sleep(SHORT / 3);
                    pipe.give(CHUNK);
                }
            })
        };
        input
            .write(b"after\n", false, SHORT)
            .expect("waited out the paste ahead of it");
        feeder.join().unwrap();
        let taken = pipe.taken();
        assert!(taken.ends_with(b"after\n"));
        assert_eq!(taken.len(), 12 * CHUNK + 6);
    }

    #[test]
    fn replies_never_land_inside_an_input() {
        let pipe = Pipe::new(CHUNK);
        let input = PaneInput::start(Box::new(pipe.clone()), || {});
        let paste = vec![b'p'; 4 * CHUNK];
        input.queue(&paste, false).unwrap();
        // The first chunk is in; the writer is stuck on the second.
        let deadline = Instant::now() + Duration::from_secs(5);
        while pipe.taken().len() < CHUNK {
            assert!(Instant::now() < deadline, "first chunk never went in");
            std::thread::sleep(Duration::from_millis(5));
        }
        input.reply(b"<reply>");
        input.queue(b"next", false).unwrap();
        pipe.give(1 << 20);
        assert!(input.settle(Duration::from_secs(5)));
        let mut expected = paste.clone();
        expected.extend_from_slice(b"<reply>next");
        assert_eq!(pipe.taken(), expected);
    }

    #[test]
    fn replies_never_wait_on_a_stuck_writer() {
        let pipe = Pipe::new(0);
        let input = PaneInput::start(Box::new(pipe.clone()), || {});
        input.queue(&vec![b'p'; CHUNK], false).unwrap();
        // The writer has taken the input and is stuck in it.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !lock(&input.0.shared.queue).jobs.is_empty() {
            assert!(Instant::now() < deadline, "the writer never took the input");
            std::thread::sleep(Duration::from_millis(5));
        }
        let started = Instant::now();
        for _ in 0..(MAX_REPLIES / 4 + 10) {
            input.reply(b"\x1b[?6c");
        }
        assert!(started.elapsed() < Duration::from_secs(1));
        pipe.give(1 << 20);
        assert!(input.settle(Duration::from_secs(5)));
        let replies = pipe.taken().len() - CHUNK;
        assert!(replies <= MAX_REPLIES, "{replies} bytes of replies kept");
        assert!(replies > 0);
    }

    #[test]
    fn a_refused_write_is_reported_and_does_not_interrupt() {
        let pipe = Pipe::new(1 << 20);
        let interrupted = Arc::new(AtomicU64::new(0));
        let input = {
            let interrupted = interrupted.clone();
            PaneInput::start(Box::new(pipe.clone()), move || {
                interrupted.fetch_add(1, Ordering::SeqCst);
            })
        };
        input.write(b"\x03", true, SHORT).expect("written");
        assert_eq!(interrupted.load(Ordering::SeqCst), 1);
        pipe.fail();
        let err = input.write(b"\x03", true, SHORT).expect_err("refused");
        assert!(err.to_string().contains("refused"), "{err}");
        assert!(err.to_string().contains("0 of 1 bytes went in"), "{err}");
        assert_eq!(interrupted.load(Ordering::SeqCst), 1, "not armed again");
    }

    #[test]
    fn closing_ends_waiting_input_and_refuses_more() {
        let pipe = Pipe::new(0);
        let input = PaneInput::start(Box::new(pipe.clone()), || {});
        input.queue(&vec![b'a'; CHUNK], false).unwrap();
        let waiter = {
            let input = input.clone();
            std::thread::spawn(move || input.write(b"queued", false, Duration::from_secs(30)))
        };
        // Both inputs are in: the first being written, the second queued.
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&input.0.shared.queue).pending < CHUNK + 6 {
            assert!(Instant::now() < deadline, "the second input never queued");
            std::thread::sleep(Duration::from_millis(5));
        }
        input.close();
        let err = waiter.join().unwrap().expect_err("dropped");
        assert!(err.to_string().contains("the pane ended first"), "{err}");
        assert!(input.queue(b"more", false).is_err());
        // The writer comes back from its blocked write and ends.
        pipe.give(1 << 20);
        assert!(input.settle(Duration::from_secs(5)));
    }

    #[test]
    fn earlier_input_past_the_limit_refuses_more() {
        let pipe = Pipe::new(0);
        let input = PaneInput::start(Box::new(pipe.clone()), || {});
        input
            .queue(&vec![b'a'; MAX_PENDING + 1], false)
            .expect("one input larger than the limit is taken on its own");
        let err = input.queue(b"b", false).expect_err("refused");
        assert!(err.to_string().contains("still waiting"), "{err}");
        input.close();
        pipe.give(usize::MAX / 2);
    }

    #[test]
    fn input_given_up_on_no_longer_counts_against_the_limit() {
        let pipe = Pipe::new(0);
        let input = PaneInput::start(Box::new(pipe.clone()), || {});
        input.queue(&vec![b'a'; CHUNK], false).unwrap();
        let err = input
            .write(&vec![b'b'; MAX_PENDING - CHUNK], false, SHORT)
            .expect_err("stalled behind the first");
        assert!(err.to_string().contains("0 of"), "{err}");
        input
            .queue(&vec![b'c'; 2 * CHUNK], false)
            .expect("the input given up on is out of the queue");
        pipe.give(1 << 20);
        assert!(input.settle(Duration::from_secs(5)));
        let taken = pipe.taken();
        assert_eq!(taken.len(), 3 * CHUNK);
        assert!(!taken.contains(&b'b'));
    }
}
