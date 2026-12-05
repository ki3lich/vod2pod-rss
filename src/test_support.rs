//! Test-only helpers shared across the modules' test suites.

use std::path::{Path, PathBuf};
use std::process::Command;

use async_trait::async_trait;
use regex::Regex;
use url::Url;

use crate::provider::{GeneratedFeed, MediaProvider};

/// A unique temp directory, removed when the guard drops — the sandbox a
/// test's staged files live in, isolated from parallel tests.
pub(crate) struct TempDir(PathBuf);

impl TempDir {
    /// Create a uniquely-named directory under the system temp dir. `tag`
    /// names the test concern, e.g. `staging-retry`.
    pub(crate) fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("vod2pod-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// Serialize tests that mutate process env vars. Env is process-global while
/// cargo runs a binary's tests in parallel threads, so any test that
/// `set_var`s must hold this lock for its whole body.
pub(crate) fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Pin one environment variable to a value for one test, restoring the
/// ambient value on drop — even when the test panics mid-await. Hold the
/// env lock for the pin's whole life: env is process-global while cargo
/// runs a binary's tests in parallel threads. The integration binaries
/// under tests/ keep their own copies of this shape — `pub(crate)` is
/// invisible across the tests/ crate boundary.
pub(crate) struct EnvPin {
    name: &'static str,
    prev: Option<String>,
}

impl EnvPin {
    pub(crate) fn set(name: &'static str, value: &str) -> Self {
        let prev = std::env::var(name).ok();
        std::env::set_var(name, value);
        Self { name, prev }
    }
}

impl Drop for EnvPin {
    fn drop(&mut self) {
        match self.prev.take() {
            Some(v) => std::env::set_var(self.name, v),
            None => std::env::remove_var(self.name),
        }
    }
}

/// One scripted `yt-dlp` answer: what it writes, how it exits, and how long it
/// takes — the delay is what drives an invocation into a caller's deadline.
#[cfg(unix)]
pub(crate) struct StubYtDlpResponse {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) exit_code: i32,
    pub(crate) delay: std::time::Duration,
}

#[cfg(unix)]
impl StubYtDlpResponse {
    /// An answer that takes no time: `stdout` on stdout, `stderr` on stderr,
    /// then `exit_code`.
    pub(crate) fn new(stdout: &str, stderr: &str, exit_code: i32) -> Self {
        Self {
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
            exit_code,
            delay: std::time::Duration::ZERO,
        }
    }

    /// Answer only after `delay` — an invocation a shorter budget times out on.
    pub(crate) fn delaying(mut self, delay: std::time::Duration) -> Self {
        self.delay = delay;
        self
    }
}

/// One `case` arm of the stub's dispatcher: `label` is the invocation number
/// it answers for (`*` for the catch-all), `files` the suffix its recorded
/// stdout and stderr files carry, and `response` what it writes and exits with.
#[cfg(unix)]
fn case_arm(dir: &Path, label: &str, files: &usize, response: &StubYtDlpResponse) -> String {
    let stdout_file = dir.join(format!("stdout.{files}"));
    let stderr_file = dir.join(format!("stderr.{files}"));
    std::fs::write(&stdout_file, &response.stdout).unwrap();
    std::fs::write(&stderr_file, &response.stderr).unwrap();
    let pause = if response.delay.is_zero() {
        String::new()
    } else {
        format!("sleep {:.3}; ", response.delay.as_secs_f64())
    };
    format!(
        "{label}) {pause}cat '{s}'; cat '{e}' >&2; exit {c};;\n",
        s = stdout_file.display(),
        e = stderr_file.display(),
        c = response.exit_code
    )
}

/// A stub `yt-dlp` installed on `PATH` that records the argv it was handed
/// and answers with a scripted stdout, stderr and exit code — the spawn seam,
/// where the wrapper's argv, its account of a failure and the number of
/// spawns are observable without YouTube. Hold [`env_lock`] for the stub's
/// whole life: it mutates `PATH`.
#[cfg(unix)]
pub(crate) struct StubYtDlp {
    _dir: TempDir,
    args_file: PathBuf,
    counter_file: PathBuf,
    _path: EnvPin,
}

#[cfg(unix)]
impl StubYtDlp {
    /// Install a stub that answers every invocation with `stdout` on stdout,
    /// `stderr` on stderr and `exit_code`.
    pub(crate) fn install(tag: &str, stdout: &str, stderr: &str, exit_code: i32) -> Self {
        Self::install_sequence(tag, &[StubYtDlpResponse::new(stdout, stderr, exit_code)])
    }

    /// Install a stub that answers its `n`th invocation with the `n`th
    /// response, repeating the last response for every invocation after the
    /// list — the seam where a retried or repeated spawn is observable.
    pub(crate) fn install_sequence(tag: &str, responses: &[StubYtDlpResponse]) -> Self {
        use std::os::unix::fs::PermissionsExt;

        assert!(!responses.is_empty(), "a stub needs at least one response");
        let dir = TempDir::new(&format!("yt-dlp-stub-{tag}"));
        let args_file = dir.path().join("argv");
        let counter_file = dir.path().join("counter");

        // Every interpolated path is a generated UUID name and every exit code
        // an integer literal, so single-quoting them in the script is safe.
        // The dispatcher walks the response list, then repeats the last arm for
        // every further invocation.
        let mut script = format!(
            "#!/bin/sh\nn=0\n[ -f '{counter}' ] && n=$(cat '{counter}')\nn=$((n+1))\n\
             echo $n > '{counter}'\nprintf '%s\\n' \"$@\" >> '{args}'\n\
             case \"$n\" in\n",
            counter = counter_file.display(),
            args = args_file.display(),
        );
        // One `case` arm per response, labelled by its invocation number, then
        // the catch-all arm that answers like the last response.
        for (index, response) in responses.iter().enumerate() {
            let n = index + 1;
            script.push_str(&case_arm(dir.path(), &n.to_string(), &n, response));
        }
        let last_response = responses.last().expect("a stub needs a response");
        let last = responses.len();
        script.push_str(&case_arm(dir.path(), "*", &last, last_response));
        script.push_str("esac\n");

        let program = dir.path().join("yt-dlp");
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();

        let path = format!(
            "{}:{}",
            dir.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let path = EnvPin::set("PATH", &path);

        Self {
            _dir: dir,
            args_file,
            counter_file,
            _path: path,
        }
    }

    /// The argv of every invocation, oldest first. Recorded by appending, so a
    /// stub that ran more than once shows each invocation's args in order. A
    /// missing record means the stub never ran, so it panics rather than
    /// passing off an empty invocation.
    pub(crate) fn recorded_args(&self) -> Vec<String> {
        std::fs::read_to_string(&self.args_file)
            .expect("the stub must record the argv it was handed")
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// How many times the stub has spawned — the observable the retry budget
    /// is asserted through. A missing counter means the stub never ran, so it
    /// panics rather than passing off a zero a test could trust.
    pub(crate) fn invocations(&self) -> usize {
        std::fs::read_to_string(&self.counter_file)
            .expect("the stub must record its invocation count")
            .trim()
            .parse()
            .expect("the stub's counter must be a number")
    }
}

/// Provider fake whose Stream URL is the media bytes themselves — a
/// YouTube-like direct-media source resolved to a scripted origin. No
/// yt-dlp, no Redis. Its whitelist is never consulted — the transcoder
/// consumes only resolution, and the transcode route's guard dispatches the
/// provider from the media URL, not the resolver's — so it is empty.
pub(crate) struct OriginProvider(pub(crate) Url);

#[async_trait]
impl MediaProvider for OriginProvider {
    async fn generate_rss_feed(&self, _channel_url: Url) -> eyre::Result<GeneratedFeed> {
        panic!("staged e2e never converts feeds")
    }

    async fn get_stream_url(&self, _media_url: &Url) -> eyre::Result<Url> {
        Ok(self.0.clone())
    }

    fn streams_direct_media(&self) -> bool {
        true
    }

    fn domain_whitelist_regexes(&self) -> Vec<Regex> {
        Vec::new()
    }
}

/// A small real mp3 fixture generated with ffmpeg's lavfi tone generator —
/// the source a scripted origin serves and transcodes re-encode. The fixture
/// dir is removed when the test ends.
pub(crate) struct MediaFixture {
    _dir: TempDir,
    pub(crate) bytes: Vec<u8>,
}

impl MediaFixture {
    pub(crate) fn new(tag: &str, duration_secs: u32) -> Self {
        let dir = TempDir::new(&format!("e2e-{tag}"));
        let fixture = dir.path().join("source.mp3");
        let generated = Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency=440:duration={duration_secs}"),
                "-acodec",
                "libmp3lame",
                "-ab",
                "64k",
                fixture.to_str().unwrap(),
            ])
            .status()
            .expect("ffmpeg must be available to run this test");
        assert!(generated.success(), "failed to generate test fixture");
        let bytes = std::fs::read(&fixture).unwrap();
        Self { _dir: dir, bytes }
    }
}

/// A real 16:9 still — the shape a YouTube thumbnail has and the artwork
/// composer must turn square. Generated by the ffmpeg `make test` provisions.
pub(crate) fn still_16_9() -> Vec<u8> {
    let output = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=1280x720",
            "-frames:v",
            "1",
            "-c:v",
            "mjpeg",
            "-f",
            "image2pipe",
            "pipe:1",
        ])
        .output()
        .expect("ffmpeg must be available to run this test");
    assert!(output.status.success(), "failed to generate the test still");
    output.stdout
}

/// A YouTube video id no earlier run can have cached: the artwork cache
/// outlives one test run, so a fixed id would make the second run serve cache
/// and skip the fetch a test asserts on.
pub(crate) fn uncached_video_id() -> String {
    format!("test{}", uuid::Uuid::new_v4().simple())
}

/// Width and height from a JPEG's SOF marker — the pixels a player would
/// decode, read independently of the encoder that wrote them.
pub(crate) fn jpeg_dimensions(jpeg: &[u8]) -> (u32, u32) {
    assert_eq!(&jpeg[..2], &[0xFF, 0xD8], "not a JPEG");
    let mut offset = 2;
    while offset + 9 < jpeg.len() {
        if jpeg[offset] != 0xFF {
            offset += 1;
            continue;
        }
        let marker = jpeg[offset + 1];
        let length = u16::from_be_bytes([jpeg[offset + 2], jpeg[offset + 3]]) as usize;
        // every SOFn frame header carries height then width
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            let height = u16::from_be_bytes([jpeg[offset + 5], jpeg[offset + 6]]) as u32;
            let width = u16::from_be_bytes([jpeg[offset + 7], jpeg[offset + 8]]) as u32;
            return (width, height);
        }
        offset += 2 + length;
    }
    panic!("no SOF marker in the JPEG");
}

/// Fast-but-real staging limits for tests outside the fetcher's own suite:
/// 1 KiB chunks, 2 in flight, tight timeouts, near-zero backoff. Tests
/// override the fields their scenario cares about with struct-update
/// syntax.
pub(crate) fn staging_test_limits() -> crate::transcoder::staging::StageLimits {
    use crate::transcoder::staging::{StageLimits, MAX_CHUNK_ATTEMPTS};
    use std::time::Duration;

    StageLimits {
        chunk_size: 1024,
        concurrency: 2,
        max_attempts: MAX_CHUNK_ATTEMPTS,
        attempt_timeout: Duration::from_secs(5),
        stage_timeout: Duration::from_secs(30),
        retry_backoff: Duration::from_millis(10),
    }
}
