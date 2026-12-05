//! The yt-dlp invocation wrapper shared by every provider: one place spawns
//! the process, enforces the timeout, and parses the output, so provider
//! implementations cannot drift apart.

use std::fmt;
use std::str::FromStr;
use std::time::{Duration, Instant};

use log::{debug, warn};
use reqwest::Url;
use tokio::process::Command;

/// How long one *resolution* may run before it is considered hung — a total
/// budget, not a per-invocation one: an attempt and the backoff after it spend
/// what the earlier attempts left, so retrying can never carry a resolution
/// past this.
pub(super) const TIMEOUT: Duration = Duration::from_secs(120);

/// Why a yt-dlp invocation failed before producing output.
#[derive(Debug)]
pub(super) enum YtDlpError {
    /// yt-dlp did not finish within the budget it was given.
    Timeout(Duration),
    /// yt-dlp could not be spawned.
    Spawn(std::io::Error),
}

impl fmt::Display for YtDlpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            YtDlpError::Timeout(budget) if budget.as_secs() > 0 => {
                write!(f, "yt-dlp timed out after {}s", budget.as_secs())
            }
            YtDlpError::Timeout(budget) => {
                write!(f, "yt-dlp timed out after {}ms", budget.as_millis())
            }
            YtDlpError::Spawn(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for YtDlpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            YtDlpError::Timeout(_) => None,
            YtDlpError::Spawn(e) => Some(e),
        }
    }
}

/// Runs `yt-dlp` with `args` and returns its raw output.
///
/// The child is killed if the future is dropped; an invocation that outlives
/// [`TIMEOUT`] fails with [`YtDlpError::Timeout`]. The exit status is not
/// inspected here: callers parse `stdout` and read the status alongside it.
pub(super) async fn run(args: &[&str]) -> Result<std::process::Output, YtDlpError> {
    run_within(args, TIMEOUT).await
}

/// [`run`] with the deadline spelled out: the attempt is killed after `budget`.
async fn run_within(args: &[&str], budget: Duration) -> Result<std::process::Output, YtDlpError> {
    let mut command = Command::new("yt-dlp");
    command.kill_on_drop(true).args(args);

    match tokio::time::timeout(budget, command.output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(e)) => Err(YtDlpError::Spawn(e)),
        Err(_) => Err(YtDlpError::Timeout(budget)),
    }
}

/// The format selector every resolved stream URL is asked for.
///
/// `bestaudio` alone fails the whole transcode when a client advertises no
/// URL-bearing audio-only format: YouTube's SABR-only streaming experiment
/// (yt-dlp issue 12482) leaves the muxed formats valid while their separate
/// audio tracks have no URL, and yt-dlp then answers "Requested format is
/// not available" for anything audio-only (seen 2026-11-22, video
/// GCGp6oa4fj8). The `/best` fallback picks the best combined format, so a
/// muxed source still transcodes — and `best` is a single format, never a
/// merge, so the answer stays one URL.
const FORMAT_SELECTOR: &str = "bestaudio/best";

/// How many spawns one resolution may take — the staging module's budget for
/// a chunk, for the same reason: the bot gate refuses invocations of the same
/// url at random while the next spawn answers (see the verbatim capture in
/// this module's tests), and without a retry that refusal reaches the
/// podcatcher as a 503, which it reports as "unable to download".
const MAX_ATTEMPTS: u32 = 3;

/// Pause before the next attempt — the staging module's backoff: the refusal
/// is upstream's verdict about this invocation, not a queue worth waiting in.
const RETRY_BACKOFF: Duration = Duration::from_millis(250);

/// Resolves the audio stream URL for `url` via
/// `yt-dlp -f <FORMAT_SELECTOR> --get-url`, plus provider-specific `extra_args`,
/// retrying a refused invocation within [`MAX_ATTEMPTS`] and [`TIMEOUT`].
pub(super) async fn stream_url(url: &Url, extra_args: &[String]) -> eyre::Result<Url> {
    stream_url_within(url, extra_args, TIMEOUT).await
}

/// [`stream_url`] with the resolution budget spelled out, so the deadline can
/// be driven at test speed.
async fn stream_url_within(
    url: &Url,
    extra_args: &[String],
    budget: Duration,
) -> eyre::Result<Url> {
    debug!("getting stream_url via yt-dlp for video: {}", url);

    let mut args: Vec<&str> = vec!["-f", FORMAT_SELECTOR, "--get-url", url.as_str()];
    args.extend(extra_args.iter().map(String::as_str));

    let deadline = Instant::now() + budget;
    let mut attempt = 1;
    let mut refusal: Option<eyre::Error> = None;

    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        // An attempt needs a budget to run in: without one, the resolution ends
        // with the failure it already has instead of spawning a doomed child.
        if left.is_zero() {
            break;
        }
        let output = match run_within(&args, left).await {
            Ok(output) => output,
            // A spawn error or a hung invocation ends the resolution: a missing
            // yt-dlp will not appear, and a hung one spent the budget it got.
            Err(e) => {
                refusal = Some(eyre::Error::new(e));
                break;
            }
        };
        match parse_stream_url(&output) {
            Ok(resolved) => return Ok(resolved),
            Err(e) if attempt < MAX_ATTEMPTS => {
                // The backoff is spent from the resolution budget too, so even
                // it cannot carry the attempt past the deadline.
                let pause = RETRY_BACKOFF.min(deadline.saturating_duration_since(Instant::now()));
                warn!(
                    "yt-dlp attempt {attempt} of {MAX_ATTEMPTS} gave no stream url; \
                     retrying in {pause:?}: {e}"
                );
                refusal = Some(e);
                attempt += 1;
                tokio::time::sleep(pause).await;
            }
            Err(e) => {
                refusal = Some(e);
                break;
            }
        }
    }

    // One shape for every failure — yt-dlp's own account plus the budget spent,
    // since this text is the operator's whole account of it (it becomes the
    // podcatcher's 503 body).
    let cause = refusal
        .map(|e| e.to_string())
        .unwrap_or_else(|| format!("the {budget:?} resolution budget was already spent"));
    Err(eyre::eyre!(
        "resolution failed after {attempt} of {MAX_ATTEMPTS} attempts: {cause}"
    ))
}

/// Reads the stream URL out of one yt-dlp invocation's output, or reports
/// what yt-dlp said instead.
///
/// A failing yt-dlp exits non-zero with empty stdout and puts its diagnosis
/// on stderr, so the error carrying that stderr is the only readable account
/// of the failure the operator and the podcatcher's 503 body get.
fn parse_stream_url(output: &std::process::Output) -> eyre::Result<Url> {
    let raw_url = std::str::from_utf8(&output.stdout).unwrap_or_default();
    let stderr = std::str::from_utf8(&output.stderr)
        .unwrap_or_default()
        .trim();
    let status = output.status;

    match Url::from_str(raw_url) {
        Ok(url) => Ok(url),
        Err(e) => {
            warn!(
                "error while parsing stream url using yt-dlp:\nerror: {}\nyt-dlp stdout: {}\nyt-dlp stderr: {}",
                e, raw_url, stderr
            );
            Err(eyre::eyre!(
                "yt-dlp gave no stream url ({status}): {e}\nyt-dlp stderr: {stderr}"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::test_support::{env_lock, StubYtDlp, StubYtDlpResponse};
    use test_log::test;

    /// Verbatim capture of the failure [`FORMAT_SELECTOR`] exists for.
    #[cfg(unix)]
    const SABR_FAILURE_STDERR: &str = "WARNING: [youtube] GCGp6oa4fj8: Some android client https formats have been skipped as they are missing a URL. YouTube may have enabled the SABR-only streaming experiment for the current session. See  https://github.com/yt-dlp/yt-dlp/issues/12482  for more details\nERROR: [youtube] GCGp6oa4fj8: Requested format is not available. Use --list-formats for a list of available formats\n";

    /// The spawned yt-dlp is asked for the muxed fallback. The env lock spans
    /// the spawn on purpose: `PATH` is process-global and the stub must stay
    /// on it while the child resolves (the house idiom, see `server::tests`).
    #[allow(clippy::await_holding_lock)]
    #[cfg(unix)]
    #[test(tokio::test)]
    async fn stream_url_asks_for_the_muxed_fallback() {
        let _env = env_lock();
        let stub = StubYtDlp::install(
            "resolved",
            "https://resolved.example.com/audio.webm\n",
            "",
            0,
        );
        let media_url = Url::parse("https://www.youtube.com/watch?v=GCGp6oa4fj8").unwrap();

        let resolved = stream_url(&media_url, &[])
            .await
            .expect("the stub answers with a URL");

        assert_eq!(resolved.as_str(), "https://resolved.example.com/audio.webm");
        assert_eq!(
            stub.recorded_args(),
            [
                "-f",
                "bestaudio/best",
                "--get-url",
                "https://www.youtube.com/watch?v=GCGp6oa4fj8"
            ]
        );
    }

    /// A failed resolution surfaces yt-dlp's own account — and spends the whole
    /// attempt budget getting it: a completed failure is retried whatever
    /// yt-dlp's diagnosis says, since nothing in its exit status separates the
    /// transient gate refusal from the permanent SABR verdict.
    #[allow(clippy::await_holding_lock)]
    #[cfg(unix)]
    #[test(tokio::test)]
    async fn failed_resolution_carries_yt_dlp_diagnosis() {
        let _env = env_lock();
        let stub = StubYtDlp::install("sabr-only", "", SABR_FAILURE_STDERR, 1);
        let media_url = Url::parse("https://www.youtube.com/watch?v=GCGp6oa4fj8").unwrap();

        let error = stream_url(&media_url, &[]).await.unwrap_err().to_string();

        assert!(
            error.contains("Requested format is not available"),
            "the error must carry yt-dlp's own diagnosis, got: {error}"
        );
        assert!(
            error.contains("exit status: 1"),
            "the error must name how yt-dlp ended, got: {error}"
        );
        assert_eq!(
            stub.invocations(),
            MAX_ATTEMPTS as usize,
            "a completed failure must be retried up to the attempt budget"
        );
    }

    /// A hung invocation ends the resolution: its budget is spent, so no spawn
    /// follows — the transcode inside which this runs has its own deadline to
    /// keep.
    #[allow(clippy::await_holding_lock)]
    #[cfg(unix)]
    #[test(tokio::test)]
    async fn a_timed_out_attempt_ends_the_resolution_without_a_retry() {
        let _env = env_lock();
        let stub = StubYtDlp::install_sequence(
            "hangs",
            &[
                StubYtDlpResponse::new("https://resolved.example.com/audio.webm\n", "", 0)
                    .delaying(Duration::from_millis(500)),
            ],
        );
        let media_url = Url::parse("https://www.youtube.com/watch?v=z4wf56CKz80").unwrap();

        let error = stream_url_within(&media_url, &[], Duration::from_millis(100))
            .await
            .unwrap_err()
            .to_string();

        assert!(
            error.contains("timed out"),
            "the error must name the deadline, got: {error}"
        );
        assert!(
            error.contains("resolution failed after 1 of 3 attempts"),
            "a timed-out attempt is the last one, and the error must say so: {error}"
        );
        assert_eq!(stub.invocations(), 1, "a spent budget must not spawn again");
    }

    /// A resolution with no budget to run in never spawns: there is nothing a
    /// child could finish inside, so the failure is reported as it stands.
    #[cfg(unix)]
    #[test(tokio::test)]
    async fn a_resolution_without_a_budget_never_spawns() {
        let media_url = Url::parse("https://www.youtube.com/watch?v=z4wf56CKz80").unwrap();

        let error = stream_url_within(&media_url, &[], Duration::ZERO)
            .await
            .unwrap_err()
            .to_string();

        assert!(
            error.contains("resolution budget was already spent"),
            "an attempt that cannot run must be reported without one, got: {error}"
        );
    }

    /// The attempts share one budget instead of each getting a fresh one: the
    /// retried spawn takes 300ms, which 400ms per attempt would allow and the
    /// ~150ms the first refusal and the backoff leave does not.
    #[allow(clippy::await_holding_lock)]
    #[cfg(unix)]
    #[test(tokio::test)]
    async fn attempts_spend_one_total_budget_not_one_budget_each() {
        let _env = env_lock();
        let stub = StubYtDlp::install_sequence(
            "shared-budget",
            &[
                StubYtDlpResponse::new("", BOT_GATE_STDERR, 1),
                StubYtDlpResponse::new("https://resolved.example.com/audio.webm\n", "", 0)
                    .delaying(Duration::from_millis(300)),
            ],
        );
        let media_url = Url::parse("https://www.youtube.com/watch?v=z4wf56CKz80").unwrap();

        let error = stream_url_within(&media_url, &[], Duration::from_millis(400))
            .await
            .unwrap_err()
            .to_string();

        assert!(
            error.contains("timed out"),
            "a retry that outlives the shared budget must time out, got: {error}"
        );
        assert!(
            error.contains("resolution failed after 2 of 3 attempts"),
            "the two spawns must be counted in the error, got: {error}"
        );
        assert_eq!(
            stub.invocations(),
            2,
            "the retry must spawn — with a budget of its own it would have answered"
        );
    }

    /// Verbatim capture of the transient failure a cold YouTube resolution
    /// hits: the bot gate refuses one invocation, the next one answers with a
    /// URL (2026-12-05, episode z4wf56CKz80).
    #[cfg(unix)]
    const BOT_GATE_STDERR: &str = "ERROR: [youtube] z4wf56CKz80: Sign in to confirm you\u{2019}re not a bot. This helps protect our community. Use --cookies-from-browser or --cookies for the authentication. See  https://github.com/yt-dlp/yt-dlp/wiki/FAQ#how-do-i-pass-cookies-to-yt-dlp  for how to manually pass cookies. Also see  https://github.com/yt-dlp/yt-dlp/wiki/Extractors#exporting-youtube-cookies  for tips on effectively exporting YouTube cookies\n";

    /// The gate refuses single invocations, so one refused spawn must not fail
    /// a download a retried spawn would have answered.
    #[allow(clippy::await_holding_lock)]
    #[cfg(unix)]
    #[test(tokio::test)]
    async fn a_refused_invocation_is_retried_and_the_next_attempt_wins() {
        let _env = env_lock();
        let stub = StubYtDlp::install_sequence(
            "bot-gate-once",
            &[
                StubYtDlpResponse::new("", BOT_GATE_STDERR, 1),
                StubYtDlpResponse::new("https://resolved.example.com/audio.webm\n", "", 0),
            ],
        );
        let media_url = Url::parse("https://www.youtube.com/watch?v=z4wf56CKz80").unwrap();

        let resolved = stream_url(&media_url, &[])
            .await
            .expect("the second attempt answers with a stream url");

        assert_eq!(resolved.as_str(), "https://resolved.example.com/audio.webm");
        assert_eq!(
            stub.invocations(),
            2,
            "a refused invocation must be retried exactly once before the url is accepted"
        );
    }

    /// A gate that refuses every attempt still fails the request, and the
    /// error names the budget it spent — an operator must be able to tell a
    /// stuck gate from a stream url that can never resolve.
    #[allow(clippy::await_holding_lock)]
    #[cfg(unix)]
    #[test(tokio::test)]
    async fn refused_attempts_fail_naming_the_attempt_budget() {
        let _env = env_lock();
        let stub = StubYtDlp::install("bot-gate-always", "", BOT_GATE_STDERR, 1);
        let media_url = Url::parse("https://www.youtube.com/watch?v=z4wf56CKz80").unwrap();

        let error = stream_url(&media_url, &[]).await.unwrap_err().to_string();

        assert!(
            error.contains("Sign in to confirm"),
            "the error must keep yt-dlp's own diagnosis, got: {error}"
        );
        assert!(
            error.contains("resolution failed after 3 of 3 attempts"),
            "the error must name the attempt budget it spent, got: {error}"
        );
        assert_eq!(
            stub.invocations(),
            3,
            "the retry budget must stop at its last attempt"
        );
    }

    /// The timeout message is part of the observable behavior of every
    /// former inline wrapper: a changed budget must change this string
    /// deliberately, not silently.
    #[test]
    fn timeout_error_names_the_budget() {
        assert_eq!(
            YtDlpError::Timeout(TIMEOUT).to_string(),
            "yt-dlp timed out after 120s"
        );
    }
}
