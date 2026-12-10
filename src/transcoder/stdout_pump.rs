//! The stdout pump: forwarding ffmpeg's transcoded stdout to the client
//! channel, and forwarding ffmpeg's stderr to the operator log.
//!
//! Two signals, two jobs. The transfer's verdict comes from the delivered
//! bytes and ffmpeg's exit status ([`next_pump_decision`], ADR 0005); the
//! stderr stream is diagnostics, capped per transfer, and never a verdict
//! ([`diagnostic_of`]). Both decisions live in pure functions; the thread
//! bodies are thin executors that observe, decide, and act — no policy of
//! their own.

use std::io::{BufRead, Read};
use std::thread::sleep;
use std::time::{Duration, Instant};

use actix_web::web::Bytes;
use log::{debug, error, info, warn};
use tokio::sync::mpsc::Sender;

use super::ChildGuard;

/// One item yielded to the client: a chunk of transcoded audio, or the error
/// that ends the transfer.
pub(super) type ChannelBytes = Result<Bytes, std::io::Error>;

/// What the pump observed between two decisions: the outcome of one stdout
/// read, or the client channel rejecting a forwarded chunk.
#[derive(Debug)]
pub(super) enum PumpObservation {
    /// A completed `read` on ffmpeg's stdout: `Ok(n)` bytes read (`n == 0` is
    /// EOF), or the read error.
    Read(std::io::Result<usize>),
    /// The client channel rejected a forwarded chunk — the receiver is gone.
    ClientGone,
    /// ffmpeg's own outcome, observed once its stdout reached EOF. The one
    /// fact about the *process* rather than the byte stream, and with the
    /// delivered bytes the whole of the verdict (ADR 0005).
    ChildExited(std::process::ExitStatus),
    /// The exit grace elapsed after stdout EOF and the pump killed the child,
    /// so the status is the pump's own doing and says nothing about the
    /// stream: the delivered bytes decide alone.
    ExitGraceExpired,
}

/// The declared transfer length and the pump's running counters. The
/// expected length is fixed for the whole transfer; the other two move with
/// every step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PumpState {
    expected_bytes_count: usize,
    sent_bytes_count: usize,
    interrupt_streak: u32,
}

impl PumpState {
    /// The state a pump starts in: nothing sent, no interruptions stacked.
    pub(super) fn start(expected_bytes_count: usize) -> Self {
        Self {
            expected_bytes_count,
            sent_bytes_count: 0,
            interrupt_streak: 0,
        }
    }
}

/// The mode the pump's next step takes, decided purely from what was
/// observed and the running state. Every way the transfer can proceed or end
/// is named here; the executor only acts modes out.
#[derive(Debug)]
pub(super) enum PumpDecision {
    /// Forward `chunk_len` bytes of the just-read buffer and keep going.
    Continue { chunk_len: usize },
    /// ffmpeg produced past the declared length: forward the remaining
    /// `remaining` bytes of the just-read buffer, then end the transfer —
    /// the declared length is fulfilled exactly.
    Truncate { remaining: usize },
    /// stdout reached EOF: wait for ffmpeg to exit (bounded by the exit
    /// grace) and decide the ending on the outcome. EOF alone is not a
    /// verdict — a complete byte stream says nothing about how the process
    /// ended.
    AwaitExit,
    /// Clean EOF within the shortfall tolerance (see
    /// [`MAX_OK_SHORTFALL_RATIO`]): pad `padding` NUL bytes up to the
    /// declared length, then end the transfer as complete.
    Pad { padding: usize },
    /// The transfer failed: surface this error as the terminating item and
    /// stop.
    Fail(std::io::Error),
    /// The client is gone: stop without sending anything further.
    Kill,
    /// Transient interruption: back off, then read again.
    Retry,
}

/// Consecutive `Interrupted` reads tolerated on the transcoded stdout before
/// the transfer is failed. The budget is per *consecutive* streak: any
/// successful read restarts it (see [`next_pump_decision`]), so transient
/// interruptions spread across a long transcode never accumulate into a
/// failure — only a sustained outage exhausts it.
pub(super) const MAX_CONSECUTIVE_READ_INTERRUPTS: u32 = 10;

/// The shortfall tolerance, named: how far below the declared length a clean
/// EOF may land — as a ratio of the declared length — and still count as a
/// finished, slightly-short stream to pad, rather than a prematurely dead
/// one to fail. Encoder overhead and duration rounding make real streams
/// land a fraction of a percent short; a googlevideo edge that delivers ~2s
/// of a 50-minute episode (the incident pinned by
/// `transcode_stream_errors_when_input_ends_far_short_of_expected`) lands
/// orders of magnitude beyond it. Current value: 10%.
pub(super) const MAX_OK_SHORTFALL_RATIO: f64 = 0.1;

/// Decide the pump's next step from one observation and the running state.
///
/// Pure: no I/O, no logging, no side effects — the executor acts the
/// returned decision out and threads the returned state into the next call.
pub(super) fn next_pump_decision(
    observation: PumpObservation,
    state: PumpState,
) -> (PumpDecision, PumpState) {
    match observation {
        PumpObservation::Read(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => {
            if state.interrupt_streak >= MAX_CONSECUTIVE_READ_INTERRUPTS {
                // The budget is consecutive: this streak never saw a
                // successful read, so the sustained outage fails the transfer.
                (PumpDecision::Fail(e), state)
            } else {
                (
                    PumpDecision::Retry,
                    PumpState {
                        interrupt_streak: state.interrupt_streak + 1,
                        ..state
                    },
                )
            }
        }
        PumpObservation::Read(Err(e)) => (PumpDecision::Fail(e), state),
        PumpObservation::ClientGone => (PumpDecision::Kill, state),
        // The process outcome, and with the delivered bytes the whole verdict.
        // A non-zero exit fails the transfer however complete the stream
        // looks: ffmpeg disowned what it wrote, and a full-length body a
        // podcatcher cannot decode is exactly the cached-garbage failure the
        // shortfall rule exists to prevent. A clean exit falls through to the
        // byte shortfall.
        PumpObservation::ChildExited(status) if !status.success() => (
            PumpDecision::Fail(std::io::Error::other(format!(
                "ffmpeg exited with {status} after {} of {} bytes",
                state.sent_bytes_count, state.expected_bytes_count
            ))),
            state,
        ),
        // The pump killed a child that outlived the exit grace, so its status
        // is the pump's own doing: judge the stream by its bytes alone, or a
        // slow reap would fail a transfer that delivered everything.
        PumpObservation::ChildExited(_) | PumpObservation::ExitGraceExpired => {
            // A clean exit is not evidence of a whole stream: an input that
            // dies early closes the pipe exactly like a finished one and
            // ffmpeg exits 0. Only the shortfall separates them. Inside
            // MAX_OK_SHORTFALL_RATIO this is a finished, slightly-short stream
            // and keeps the historical padding; beyond it the upstream ended
            // prematurely, and padding would hand out a full-length body of
            // mostly NUL bytes that podcatchers cache and cannot play — a
            // broken transfer beats cached zeros, so fail it.
            let shortfall = state.expected_bytes_count - state.sent_bytes_count;
            if shortfall as f64 > state.expected_bytes_count as f64 * MAX_OK_SHORTFALL_RATIO {
                return (
                    PumpDecision::Fail(std::io::Error::other(format!(
                        "media stream ended prematurely: got {} of {} bytes",
                        state.sent_bytes_count, state.expected_bytes_count
                    ))),
                    state,
                );
            }
            (PumpDecision::Pad { padding: shortfall }, state)
        }
        PumpObservation::Read(Ok(read_bytes)) => {
            // Any successful read restarts the interruption budget: only
            // *consecutive* interruptions may exhaust it, so isolated
            // transient interruptions across a long transcode can never
            // accumulate into a failure.
            let state = PumpState {
                interrupt_streak: 0,
                ..state
            };
            if read_bytes == 0 {
                // EOF is not the verdict (ADR 0005): a complete byte stream
                // can still come from a process that then disowns it. Ask for
                // the outcome.
                return (PumpDecision::AwaitExit, state);
            }
            if state.sent_bytes_count + read_bytes > state.expected_bytes_count {
                // The declared length is the transfer's total: hand over only
                // what is still owed and stop counting.
                return (
                    PumpDecision::Truncate {
                        remaining: state.expected_bytes_count - state.sent_bytes_count,
                    },
                    state,
                );
            }
            (
                PumpDecision::Continue {
                    chunk_len: read_bytes,
                },
                PumpState {
                    sent_bytes_count: state.sent_bytes_count + read_bytes,
                    ..state
                },
            )
        }
    }
}

/// How many diagnostic lines per transfer reach the operator log. A single
/// transfer was once logged as hundreds of concatenated lines; past this cap
/// the rest are counted and reported in a summary instead.
pub(super) const MAX_LOGGED_DIAGNOSTIC_LINES: usize = 20;

/// What one stderr read means for the operator log — and only for the log.
/// No variant can end a transfer: ffmpeg logs *recoverable* conditions at
/// error level (a connection reuse it then works around, a retried segment),
/// so the text says nothing about the delivered stream (ADR 0005).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Diagnostic {
    /// Print this line and keep reading.
    Log,
    /// Past the cap: count it and keep reading.
    Count,
    /// stderr reached EOF: ffmpeg said everything it had to say.
    Closed,
    /// Reading stderr failed: print the reason and stop reading.
    Failed(String),
}

/// Decide what one stderr read means, per the diagnostics policy above.
/// `logged` is how many lines already reached the log this transfer.
pub(super) fn diagnostic_of(read: std::io::Result<usize>, logged: usize) -> Diagnostic {
    match read {
        // `read_line` reports EOF as zero bytes read: nothing written.
        Ok(0) => Diagnostic::Closed,
        Ok(_) if logged < MAX_LOGGED_DIAGNOSTIC_LINES => Diagnostic::Log,
        Ok(_) => Diagnostic::Count,
        Err(e) => Diagnostic::Failed(e.to_string()),
    }
}

/// How long to wait before retrying an `Interrupted` stdout read.
const READ_INTERRUPT_BACKOFF: Duration = Duration::from_secs(1);

/// How long a child may take to exit after closing its stdout before the pump
/// kills it. ffmpeg is done writing at that point and exits at once; the grace
/// exists so a wedged process cannot pin a pump thread (and the request's
/// channel) forever, not to wait for real work.
const EXIT_GRACE: Duration = Duration::from_secs(5);

/// How often [`wait_bounded`] re-checks a child that has not exited yet.
const EXIT_POLL: Duration = Duration::from_millis(25);

/// Spawn the pump's two threads — the stdout forwarder (owns `child` and
/// stops/reaps it when the transfer ends) and the stderr policy enforcer —
/// both thin executors of their decision functions.
pub(super) fn spawn_pump_threads(
    child: ChildGuard,
    stdout: std::process::ChildStdout,
    stderr: std::process::ChildStderr,
    tx: Sender<ChannelBytes>,
    expected_bytes_count: usize,
) {
    // stderr thread: diagnostics only, so it holds no sender
    std::thread::spawn(move || run_stderr_thread(stderr));

    // stdout thread
    std::thread::spawn(move || {
        pump_ffmpeg_stdout(
            stdout,
            child,
            tx,
            expected_bytes_count,
            READ_INTERRUPT_BACKOFF,
        )
    });
}

/// The stderr thread: forward ffmpeg's diagnostics to the operator log as they
/// arrive, deciding each line through [`diagnostic_of`]. Nothing here can end
/// a transfer — the verdict is the pump's (ADR 0005).
fn run_stderr_thread(err: impl Read) {
    let mut reader = std::io::BufReader::new(err);
    let mut line = String::new();
    let mut logged = 0usize;
    let mut counted = 0usize;
    loop {
        line.clear();
        let read = reader.read_line(&mut line);
        match diagnostic_of(read, logged) {
            Diagnostic::Log => {
                warn!("ffmpeg: {}", line.trim_end());
                logged += 1;
            }
            Diagnostic::Count => counted += 1,
            Diagnostic::Closed => {
                debug!("ffmpeg stderr closed");
                break;
            }
            Diagnostic::Failed(reason) => {
                error!("failed to read ffmpeg's diagnostics: {reason}");
                break;
            }
        }
    }
    if counted > 0 {
        // info, not debug: the summary is how an operator learns the transfer
        // was noisier than the cap shows.
        info!(
            "ffmpeg diagnostics: {} lines, {} past the logging cap",
            logged + counted,
            counted
        );
    }
}

/// Forward ffmpeg's transcoded stdout to the client channel: the thin
/// executor of [`next_pump_decision`].
///
/// Runs on its own thread (blocking reads): reads `out` in chunks, asks
/// [`next_pump_decision`] what the step means, and acts the decision out —
/// forwarding chunks, truncating over-delivery, padding shortfalls, failing
/// the transfer, or backing off retries. It holds no policy of its own.
fn pump_ffmpeg_stdout<R: Read>(
    mut out: R,
    mut child: ChildGuard,
    tx_stdout: Sender<ChannelBytes>,
    expected_bytes_count: usize,
    interrupt_backoff: Duration,
) {
    const BUFFER_SIZE: usize = 16384;
    let mut buff: [u8; BUFFER_SIZE] = [0; BUFFER_SIZE];
    let mut state = PumpState::start(expected_bytes_count);
    // An observation the previous step produced rather than read, so the exit
    // path runs through the same decide-then-act loop as every other step.
    let mut pending: Option<PumpObservation> = None;
    loop {
        let observation = match pending.take() {
            Some(observation) => observation,
            None => PumpObservation::Read(out.read(&mut buff)),
        };
        let (decision, next_state) = next_pump_decision(observation, state);
        state = next_state;
        match decision {
            PumpDecision::AwaitExit => {
                pending = Some(match wait_bounded(&mut child, EXIT_GRACE, EXIT_POLL) {
                    Some(status) => PumpObservation::ChildExited(status),
                    None => {
                        warn!(
                            "ffmpeg did not exit within {EXIT_GRACE:?} of closing its stdout; \
                             killing it and judging the stream by its bytes"
                        );
                        stop_child(&mut child);
                        PumpObservation::ExitGraceExpired
                    }
                });
            }
            PumpDecision::Continue { chunk_len } => {
                if let Err(e) =
                    tx_stdout.blocking_send(Ok(Bytes::copy_from_slice(&buff[..chunk_len])))
                {
                    debug!("{}", e);
                    // The receiver is gone. That observation goes through the
                    // same decision function as everything else; it can only
                    // decide kill.
                    match next_pump_decision(PumpObservation::ClientGone, state).0 {
                        PumpDecision::Kill => {
                            info!("connection to client dropped, stopping transcode");
                            stop_child(&mut child);
                            break;
                        }
                        other => {
                            unreachable!("a client-gone observation decides kill, got {other:?}")
                        }
                    }
                }
            }
            PumpDecision::Truncate { remaining } => {
                _ = tx_stdout.blocking_send(Ok(Bytes::copy_from_slice(&buff[..remaining])));
                info!("transcoded everything in partial request");
                stop_child(&mut child);
                break;
            }
            PumpDecision::Pad { padding } => {
                info!("transcoded everything");
                debug!("sending {padding} bytes of padding");
                const NULL_BUFF: [u8; BUFFER_SIZE] = [0; BUFFER_SIZE];
                let mut padding = padding;
                while padding > 0 {
                    let chunk = padding.min(BUFFER_SIZE);
                    _ = tx_stdout.blocking_send(Ok(Bytes::copy_from_slice(&NULL_BUFF[..chunk])));
                    padding -= chunk;
                }
                _ = child.wait();
                break;
            }
            PumpDecision::Fail(e) => {
                error!("{e}");
                fail_transfer(&tx_stdout, &mut child, e);
                break;
            }
            PumpDecision::Kill => unreachable!("only a client-gone observation decides kill"),
            PumpDecision::Retry => {
                warn!("read was interrupted, retrying in {interrupt_backoff:?}");
                sleep(interrupt_backoff);
            }
        }
    }
}

/// Wait for the child to exit, giving up after `grace`. `None` means it was
/// still running when the grace elapsed, or could not be polled at all, and
/// the caller kills it and judges the stream by its bytes.
fn wait_bounded(
    child: &mut ChildGuard,
    grace: Duration,
    poll: Duration,
) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() >= deadline => return None,
            Ok(None) => sleep(poll),
            Err(e) => {
                warn!("could not poll ffmpeg's exit status: {e}");
                return None;
            }
        }
    }
}

/// Stop ffmpeg and reap it: the transfer is over while the child may still
/// be producing. Killing an already-exited child is a no-op error, ignored.
fn stop_child(child: &mut ChildGuard) {
    _ = child.kill();
    _ = child.wait();
}

/// Surface `e` to the client as the transfer's terminating error, then stop
/// ffmpeg and the pump: the transfer is over, and reading on could only
/// produce items after the error the client already saw.
fn fail_transfer(tx_stdout: &Sender<ChannelBytes>, child: &mut ChildGuard, e: std::io::Error) {
    if let Err(err) = tx_stdout.blocking_send(Err(e)) {
        error!("unexpected error occurred:");
        error!("{}", err);
    }
    stop_child(child);
}

#[cfg(test)]
mod test {
    use super::*;
    use tokio::sync::mpsc::channel;

    fn interrupted() -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "synthetic read interruption",
        )
    }

    #[test]
    fn interruptions_interleaved_with_reads_do_not_exhaust_retry_budget() {
        // The retry budget is consecutive, not cumulative: any successful
        // read restarts it, so a long transcode survives arbitrarily many
        // isolated interruptions. A counter that never resets treats each
        // interruption as draining one shared lifetime budget, and enough of
        // them over a long transcode kill an otherwise healthy stream.
        const CHUNK_LEN: usize = 100;
        // Far more interruptions than the budget tolerates in a row.
        const INTERLEAVED_INTERRUPTIONS: usize = 15;
        let expected = INTERLEAVED_INTERRUPTIONS * CHUNK_LEN;
        let mut state = PumpState::start(expected);
        for _ in 0..INTERLEAVED_INTERRUPTIONS {
            let (decision, next) =
                next_pump_decision(PumpObservation::Read(Err(interrupted())), state);
            assert!(
                matches!(decision, PumpDecision::Retry),
                "stream failed under interruptions interleaved with successful reads: {decision:?}"
            );
            state = next;
            let (decision, next) = next_pump_decision(PumpObservation::Read(Ok(CHUNK_LEN)), state);
            assert!(
                matches!(decision, PumpDecision::Continue { .. }),
                "a successful read must keep the stream going, got {decision:?}"
            );
            state = next;
        }
        // Every interruption hit a fresh budget because every read restarted
        // it: the clean EOF lands as a complete transfer with no shortfall.
        assert_eq!(state.sent_bytes_count, expected);
        let (decision, state) = next_pump_decision(PumpObservation::Read(Ok(0)), state);
        assert!(
            matches!(decision, PumpDecision::AwaitExit),
            "EOF is not a verdict: the process outcome decides it, got {decision:?}"
        );
        let (decision, _) = next_pump_decision(PumpObservation::ChildExited(exited(0)), state);
        assert!(
            matches!(decision, PumpDecision::Pad { padding: 0 }),
            "expected a complete transfer, got {decision:?}"
        );
    }

    #[test]
    fn consecutive_interruptions_beyond_retry_budget_fail_the_stream() {
        // The other half of the retry contract: a sustained outage —
        // interruptions back to back, never a successful read in between —
        // must still fail the transfer instead of retrying forever. The
        // reset-on-success repair must not turn the budget into a no-op.
        let mut state = PumpState::start(1000);
        for _ in 0..MAX_CONSECUTIVE_READ_INTERRUPTS {
            let (decision, next) =
                next_pump_decision(PumpObservation::Read(Err(interrupted())), state);
            assert!(
                matches!(decision, PumpDecision::Retry),
                "interrupted within the budget, got {decision:?}"
            );
            state = next;
        }
        let (decision, _) = next_pump_decision(PumpObservation::Read(Err(interrupted())), state);
        assert!(
            matches!(decision, PumpDecision::Fail(_)),
            "a sustained outage must fail the transfer, got {decision:?}"
        );
    }

    /// A byte source whose read outcomes are scripted in advance, so the
    /// stdout pump can be driven through interruption/success sequences
    /// deterministically — no signals, no pipes, no real ffmpeg.
    struct ScriptedSource {
        steps: std::collections::VecDeque<std::io::Result<Vec<u8>>>,
    }

    impl Read for ScriptedSource {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.steps.pop_front() {
                Some(Ok(data)) => {
                    let n = data.len().min(buf.len());
                    buf[..n].copy_from_slice(&data[..n]);
                    Ok(n)
                }
                Some(Err(e)) => Err(e),
                // Script exhausted: the source is done.
                None => Ok(0),
            }
        }
    }

    /// A real child for the pump's stop/reap semantics; `true` exits
    /// immediately and is reaped without side effects.
    fn spawned_child() -> ChildGuard {
        ChildGuard(std::process::Command::new("true").spawn().unwrap())
    }

    #[test]
    fn pump_executor_survives_interruptions_interleaved_with_reads() {
        // Executor-level pin of the retry contract: the decision logic is
        // tested directly above; this proves the executor threads the state
        // through the real loop without dropping it.
        const CHUNK_LEN: usize = 100;
        // Far more interruptions than the budget tolerates in a row.
        const INTERLEAVED_INTERRUPTIONS: usize = 15;
        let mut steps = std::collections::VecDeque::new();
        for _ in 0..INTERLEAVED_INTERRUPTIONS {
            steps.push_back(Err(interrupted()));
            steps.push_back(Ok(vec![0xAA; CHUNK_LEN]));
        }
        steps.push_back(Ok(Vec::new())); // clean EOF
        let expected = INTERLEAVED_INTERRUPTIONS * CHUNK_LEN;

        let (tx, mut rx) = channel(100);
        std::thread::spawn(move || {
            pump_ffmpeg_stdout(
                ScriptedSource { steps },
                spawned_child(),
                tx,
                expected,
                Duration::ZERO,
            );
        });

        // Mirror the real consumer: stop at the first error — that is where
        // a budget exhaustion would end the transfer.
        let mut received = 0usize;
        let mut stream_err = None;
        while let Some(item) = rx.blocking_recv() {
            match item {
                Ok(bytes) => received += bytes.len(),
                Err(e) => {
                    stream_err = Some(e);
                    break;
                }
            }
        }

        assert!(
            stream_err.is_none(),
            "stream failed under interruptions interleaved with successful reads: {stream_err:?}"
        );
        assert_eq!(received, expected, "stream was cut short by interruptions");
    }

    #[test]
    fn pump_executor_fails_sustained_outage_and_stops() {
        // The executor surfaces exactly one terminating error for a
        // sustained outage and then stops producing.
        let steps: std::collections::VecDeque<_> = (0..MAX_CONSECUTIVE_READ_INTERRUPTS + 1)
            .map(|_| Err(interrupted()))
            .collect();

        let (tx, mut rx) = channel(100);
        std::thread::spawn(move || {
            pump_ffmpeg_stdout(
                ScriptedSource { steps },
                spawned_child(),
                tx,
                1000,
                Duration::ZERO,
            );
        });

        match rx.blocking_recv().expect("stream ended without any item") {
            Ok(_) => panic!("stream delivered data through a sustained interruption outage"),
            Err(e) => info!("stream failed as expected: {e}"),
        }
        assert!(
            rx.blocking_recv().is_none(),
            "pump kept producing after failing the transfer"
        );
    }

    #[test]
    fn pump_executor_truncates_over_delivery_to_the_declared_length() {
        // Over-delivery is cut at the declared length: the executor forwards
        // the just-read buffer sliced to what is still owed, then stops.
        let mut steps = std::collections::VecDeque::new();
        steps.push_back(Ok(vec![0xAA; 60]));
        steps.push_back(Ok(vec![0xBB; 60])); // 60 + 60 > 100: only 40 owed

        let (tx, mut rx) = channel(100);
        std::thread::spawn(move || {
            pump_ffmpeg_stdout(
                ScriptedSource { steps },
                spawned_child(),
                tx,
                100,
                Duration::ZERO,
            );
        });

        let mut received: Vec<u8> = Vec::new();
        while let Some(item) = rx.blocking_recv() {
            match item {
                Ok(bytes) => received.extend_from_slice(&bytes),
                Err(e) => panic!("over-delivery must truncate, not fail: {e}"),
            }
        }

        assert_eq!(
            received.len(),
            100,
            "transfer must end at the declared length"
        );
        assert!(received[..60].iter().all(|&b| b == 0xAA));
        assert!(
            received[60..].iter().all(|&b| b == 0xBB),
            "the owed tail of the over-delivering chunk must be forwarded"
        );
    }

    #[test]
    fn pump_executor_pads_a_short_eof_to_the_declared_length() {
        // A clean EOF inside the shortfall tolerance completes the transfer
        // with NUL padding up to the declared length.
        let mut steps = std::collections::VecDeque::new();
        steps.push_back(Ok(vec![0xAA; 950]));
        steps.push_back(Ok(Vec::new())); // clean EOF, 50 short of 1000 (5%)

        let (tx, mut rx) = channel(100);
        std::thread::spawn(move || {
            pump_ffmpeg_stdout(
                ScriptedSource { steps },
                spawned_child(),
                tx,
                1000,
                Duration::ZERO,
            );
        });

        let mut received: Vec<u8> = Vec::new();
        while let Some(item) = rx.blocking_recv() {
            match item {
                Ok(bytes) => received.extend_from_slice(&bytes),
                Err(e) => panic!("a small undershoot must be padded, not failed: {e}"),
            }
        }

        assert_eq!(
            received.len(),
            1000,
            "padding must complete the declared length"
        );
        assert!(received[..950].iter().all(|&b| b == 0xAA));
        assert!(
            received[950..].iter().all(|&b| b == 0),
            "the shortfall must be padded with NUL bytes"
        );
    }

    #[test]
    fn production_diagnostic_line_reaches_the_log() {
        // The production line behind ADR 0005: ffmpeg logs a *recoverable*
        // condition (the googlevideo edge redirects a segment to another host,
        // the persistent connection is refused and a fresh one opened) at
        // error level. Here it is a line to log; that it cannot fail a
        // transfer is carried by the end-to-end pin, because this function's
        // answer has no failure variant to assert on.
        let line = "[https @ 0x55c6dcaf1140] Cannot reuse HTTP connection for different \
                    host: rr3---sn-u2oxu-f5fer.googlevideo.com:-1 != \
                    rr1---sn-x0gvoxu2a-f5fl.googlevideo.com:-1\n";
        assert_eq!(
            diagnostic_of(Ok(line.len()), 0),
            Diagnostic::Log,
            "a diagnostic line belongs in the operator log, not in a verdict"
        );
    }

    #[test]
    fn diagnostics_past_the_cap_are_counted_not_printed() {
        // One failed transfer produced 268 such lines. Past the cap they are
        // counted so the summary still reports their volume.
        assert_eq!(
            diagnostic_of(Ok(120), MAX_LOGGED_DIAGNOSTIC_LINES),
            Diagnostic::Count
        );
        assert_eq!(
            diagnostic_of(Ok(120), MAX_LOGGED_DIAGNOSTIC_LINES - 1),
            Diagnostic::Log,
            "the cap's last slot still prints"
        );
    }

    #[test]
    fn diagnostics_eof_ends_the_read() {
        // ffmpeg runs with `-loglevel error`: a closed stderr with nothing
        // written is the normal end of output.
        assert_eq!(diagnostic_of(Ok(0), 0), Diagnostic::Closed);
    }

    #[test]
    fn diagnostics_read_failure_ends_the_read() {
        // A broken stderr pipe is a fault of the diagnostics channel, not
        // evidence about the audio: the read stops, the transcode decides on
        // its own terms.
        let read_failure =
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "synthetic stderr fault");
        match diagnostic_of(Err(read_failure), 0) {
            Diagnostic::Failed(reason) => assert!(
                reason.contains("synthetic stderr fault"),
                "the reason must carry the read error, got: {reason}"
            ),
            other => panic!("a diagnostics read failure must end the read, got {other:?}"),
        }
    }

    #[test]
    fn fatal_read_error_fails_the_transfer() {
        // Any read error that is not a transient interruption — a broken
        // pipe, an I/O fault on ffmpeg's stdout — ends the transfer with
        // that error; there is no retry for it.
        let state = PumpState::start(1000);
        let broken_pipe =
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "synthetic stdout fault");

        let (decision, _) = next_pump_decision(PumpObservation::Read(Err(broken_pipe)), state);

        assert!(
            matches!(decision, PumpDecision::Fail(_)),
            "a fatal read error must fail the transfer, got {decision:?}"
        );
    }

    #[test]
    fn client_disconnect_decides_kill() {
        // The channel rejecting a forwarded chunk means the podcatcher is
        // gone: stop the transfer without sending anything further.
        let state = PumpState::start(1000);

        let (decision, state) = next_pump_decision(PumpObservation::ClientGone, state);

        assert!(
            matches!(decision, PumpDecision::Kill),
            "expected kill on a client disconnect, got {decision:?}"
        );
        assert_eq!(state, PumpState::start(1000));
    }

    #[test]
    fn interrupted_read_below_the_budget_retries_and_stacks_the_streak() {
        let state = PumpState {
            expected_bytes_count: 1000,
            sent_bytes_count: 400,
            interrupt_streak: 3,
        };

        let (decision, state) =
            next_pump_decision(PumpObservation::Read(Err(interrupted())), state);

        assert!(
            matches!(decision, PumpDecision::Retry),
            "expected a retry for a transient interruption, got {decision:?}"
        );
        assert_eq!(state.interrupt_streak, 4);
        assert_eq!(state.sent_bytes_count, 400);
    }

    /// The exit status of a real child with `code`, so the pins exercise the
    /// type the pump actually observes rather than a stand-in.
    fn exited(code: i32) -> std::process::ExitStatus {
        std::process::Command::new("sh")
            .args(["-c", &format!("exit {code}")])
            .status()
            .unwrap()
    }

    #[test]
    fn shortfall_beyond_the_ratio_fails_after_ffmpeg_exits_cleanly() {
        // 900 short of 1000 is 90% — far beyond the tolerance: the upstream
        // ended prematurely, and padding would dress the corpse up as a
        // full-length transfer. ffmpeg exiting 0 does not save it: an input
        // that closes early is indistinguishable from a finished one at the
        // process level too, so the bytes carry the verdict.
        let state = PumpState {
            expected_bytes_count: 1000,
            sent_bytes_count: 100,
            interrupt_streak: 0,
        };

        let (decision, _) = next_pump_decision(PumpObservation::ChildExited(exited(0)), state);

        match decision {
            PumpDecision::Fail(e) => assert!(
                e.to_string().contains("got 100 of 1000"),
                "the failure must carry the shortfall for diagnosis, got: {e}"
            ),
            other => panic!("expected a transfer failure, got {other:?}"),
        }
    }

    #[test]
    fn shortfall_within_the_ratio_pads_to_the_declared_length() {
        // 50 short of 1000 is 5% — inside the shortfall tolerance: a finished,
        // slightly-short stream, completed by padding rather than failed.
        let state = PumpState {
            expected_bytes_count: 1000,
            sent_bytes_count: 950,
            interrupt_streak: 0,
        };

        let (decision, state) = next_pump_decision(PumpObservation::ChildExited(exited(0)), state);

        assert!(
            matches!(decision, PumpDecision::Pad { padding: 50 }),
            "expected padding of the 50-byte shortfall, got {decision:?}"
        );
        assert_eq!(state.sent_bytes_count, 950);
    }

    #[test]
    fn eof_defers_the_verdict_to_the_process_outcome() {
        // The bytes cannot decide the ending on their own: a stream can be
        // complete while ffmpeg is still exiting. EOF asks for the process
        // outcome, whatever the running counts say.
        for (sent, expectation) in [(1000usize, "complete"), (100, "short")] {
            let state = PumpState {
                expected_bytes_count: 1000,
                sent_bytes_count: sent,
                interrupt_streak: 0,
            };
            let (decision, _) = next_pump_decision(PumpObservation::Read(Ok(0)), state);
            assert!(
                matches!(decision, PumpDecision::AwaitExit),
                "a {expectation} stream must still wait for ffmpeg to exit, got {decision:?}"
            );
        }
    }

    #[test]
    fn non_zero_exit_fails_a_complete_transfer() {
        // The verdict this change exists for (ADR 0005): a full-length stream
        // whose process then exits non-zero is a failed transfer — ffmpeg
        // disowned the tail it produced, and a podcatcher that caches a
        // full-length body it cannot decode skips the episode. The status,
        // not the byte count, decides.
        let state = PumpState {
            expected_bytes_count: 1000,
            sent_bytes_count: 1000,
            interrupt_streak: 0,
        };

        let (decision, _) = next_pump_decision(PumpObservation::ChildExited(exited(1)), state);

        match decision {
            PumpDecision::Fail(e) => {
                let message = e.to_string();
                assert!(
                    message.contains("exited"),
                    "the failure must name the process outcome, got: {message}"
                );
            }
            other => panic!("a non-zero exit must fail the transfer, got {other:?}"),
        }
    }

    #[test]
    fn exit_grace_expiry_judges_by_the_delivered_bytes() {
        // A child that outlives the exit grace is killed by the pump, so its
        // status says nothing about the stream: the bytes decide alone, or the
        // pump would fail every transfer whose ffmpeg is slow to reap.
        let state = PumpState {
            expected_bytes_count: 1000,
            sent_bytes_count: 950,
            interrupt_streak: 0,
        };

        let (decision, _) = next_pump_decision(PumpObservation::ExitGraceExpired, state);

        assert!(
            matches!(decision, PumpDecision::Pad { padding: 50 }),
            "a self-inflicted kill must not fail a complete stream, got {decision:?}"
        );
    }

    #[test]
    fn over_delivery_truncates_to_the_declared_length() {
        let state = PumpState {
            expected_bytes_count: 1000,
            sent_bytes_count: 800,
            interrupt_streak: 0,
        };

        let (decision, state) = next_pump_decision(PumpObservation::Read(Ok(400)), state);

        assert!(
            matches!(decision, PumpDecision::Truncate { remaining: 200 }),
            "expected truncation to the 200 still-declared bytes, got {decision:?}"
        );
        // The over-delivering read is not counted: the declared length is the
        // transfer's total.
        assert_eq!(state.sent_bytes_count, 800);
    }

    #[test]
    fn read_within_declared_length_continues_and_counts() {
        let state = PumpState::start(1000);

        let (decision, state) = next_pump_decision(PumpObservation::Read(Ok(400)), state);

        assert!(
            matches!(decision, PumpDecision::Continue { chunk_len: 400 }),
            "expected continue with the read chunk, got {decision:?}"
        );
        assert_eq!(state.sent_bytes_count, 400);
        assert_eq!(state.interrupt_streak, 0);
    }
}
