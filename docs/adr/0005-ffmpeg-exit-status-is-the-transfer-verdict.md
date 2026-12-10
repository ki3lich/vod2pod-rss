# 0005 — ffmpeg's exit status is a transfer's verdict, never its stderr

Date: 2026-12-10

## Status

Accepted. Replaces the stderr rule the stdout pump was built on ("any line
ffmpeg writes to stderr fails the stream").

## Context

On 2026-12-10 two episodes failed every download at the last bytes: ffmpeg had
exited 0 and delivered the whole declared length (32000 of 32000 bytes in the
reproduction), and the transfer was failed anyway, on text ffmpeg wrote to
stderr:

```text
[https @ 0x55c6dcaf1140] Cannot reuse HTTP connection for different host: rr3---sn-u2oxu-f5fer.googlevideo.com:-1 != rr1---sn-x0gvoxu2a-f5fl.googlevideo.com:-1
```

That line is a *recoverable* condition: the googlevideo edge answers a segment
with a redirect to another node, the persistent connection no longer matches
the next segment URL, the http layer refuses the reuse, and the HLS demuxer
opens a fresh connection and carries on (`libavformat/hls.c`). One production
transfer logged hundreds of such lines across 230 connections and still
delivered every byte.

The rule it broke assumed `-loglevel error` means "stderr stays silent unless
something is genuinely wrong". ffmpeg reports recoverable conditions at error
level. Because the stderr thread read the pipe to end-of-file before judging,
the failure landed *after* the last byte: the client saw a complete download
with a broken body and discarded it.

## Decision

The ending of a Transcode is a **Transcode Verdict**, decided at EOF by two
things and nothing else: the bytes delivered against the declared length, and
ffmpeg's exit status.

1. **A non-zero exit fails the transfer**, however complete the stream looks.
   ffmpeg disowned what it wrote; a full-length body a podcatcher caches and
   then cannot decode is the failure the shortfall tolerance already exists to
   prevent.
2. **A clean exit falls through to the byte shortfall**: inside the tolerance
   the stream is complete and padded to the declared length, beyond it the
   upstream ended prematurely and the transfer fails (ADR 0002's byte-count
   formula remains the declared length).
3. **A child that outlives the exit grace is killed**, and its status then
   says nothing about the stream: the delivered bytes decide alone.
4. **ffmpeg's stderr is diagnostics** — printed to the operator log as it
   arrives, capped per transfer with the remainder counted — and no line can
   end a transfer. A failure to read stderr at all stops reading it and
   nothing else.

## Considered options

- **Silence the trigger (`-http_persistent 0`).** Measured: identical output,
  no diagnostic, and a TLS handshake for every segment that currently reuses a
  connection. It removes today's line and leaves the text heuristic in place
  for the next recoverable line ffmpeg logs — and those are not rare (partial
  segments, retried requests, corrupt packets ffmpeg conceals).
- **Wait for an ffmpeg that stops logging it.** Measured against a redirecting
  origin: 5.1 and 7.1 both log it, 9.0.2 does not. The image's ffmpeg comes
  from Debian (bookworm 5.1, trixie 7.1), so the quiet version is not reachable
  by a base-image bump — and a verdict model that depends on a base image
  staying ahead of ffmpeg's log levels is not a model.
- **Rank the lines** (fail on some, log others). Every ranking is a text
  pattern that drifts with ffmpeg's wording, and the verdict would still be
  inferred from prose instead of from what the process did.

## Consequences

- A transfer ffmpeg recovers through is served with whatever glitch it
  contained. The shortfall tolerance is the only guard on body length; there is
  no longer a text-based guard on body *quality*.
- The client's error for a failed transfer is a short reason naming the outcome
  (`ffmpeg exited with exit status: 1 after …`), not ffmpeg's text. The text
  stays in the operator log, where it belongs.
- Diagnostics are capped per transfer, so one pathological episode cannot put
  hundreds of lines into a single log record.
- The pin is behavioural and version-independent: a scripted HLS origin that
  redirects segments (which every ffmpeg version exercises, whether or not it
  logs) plus the pump's decision pins. Upgrading ffmpeg cannot quietly turn
  them into no-ops.
