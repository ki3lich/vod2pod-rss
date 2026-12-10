# 0006 — A staged source is named for its own bytes

Date: 2026-12-10

## Status

Accepted.

## Context

The Source Stage writes its file to `vod2pod-stage-<uuid>` — no extension. For
ffmpeg before 7 the name did not matter: `hls_probe` matched `#EXTM3U` and a
playlist tag and took the file. From 7 on, the probe also asks the *name* to
agree: a body that looks like HLS is refused unless the file name ends in
`m3u8`/`m3u`, the mime type says HLS, or the URL ends that way. A staged file is
a `file://` path, so it has no mime type and no URL extension to fall back on.
It is refused outright:

```text
Not detecting m3u8/hls with non standard extension and non standard mime type
[in#0 @ 0x…] Error opening input: Invalid data found when processing input
```

ffmpeg then exits `183` (the low byte of `AVERROR_INVALIDDATA`) after delivering
zero bytes. On 2026-12-10 that was every download of two episodes, four
transfers, all dead at 0 bytes — the day the runtime image moved from bookworm's
ffmpeg 5.1 to trixie's 7.1. The verdict fix in ADR 0005 was not the cause and
could not have been: ffmpeg never opened the input.

Read in Debian's sources: bookworm 5.1.9's `hls_probe` has no name check, trixie
7.1.6's does. Measured on the binaries `mise` installs: 7.1.1 (the pin) and 9.0.2
both refuse the same file. The bug was latent in the suite too — every fixture
served its playlist under an `index.m3u8` name, so nothing exercised a staged
playlist's UUID name.

## Decision

After a successful stage, read the file's first seven bytes. A body that opens
with `#EXTM3U` is an HLS playlist and is renamed to `<reserved>.m3u8`; anything
else keeps the reserved name. A read or rename that fails leaves the name alone
and logs — ffmpeg's own complaint about the file beats a guessed name.

`#EXTM3U` at offset 0 is the probe's own precondition, so the name follows the
same rule the demuxer applies to the content rather than guessing from the URL.

## Considered options

- **Force the demuxer:** `-f hls` in the ffmpeg command. It bypasses detection
  for every staged source, so a non-playlist body would be misread, and it
  hides the probe the name is meant to satisfy.
- **Revert to bookworm.** Leaves the bug latent: 7.1.1, the pin the suite runs,
  refuses too, so the next base-image bump brings it back.
- **`-extension_picky 0`.** It governs segment URL extensions inside the HLS
  demuxer, not the playlist probe. Not a lever here.
- **Take the extension from the source URL.** The URL that produced this
  playlist ends in `index.m3u8`, but provider URLs are not obliged to carry an
  extension, and the bytes are already local.

## Consequences

Staged playlists transcode on any ffmpeg the image may ship, so a base-image
bump no longer silently breaks HLS sources. Staged media keeps its UUID name —
ffmpeg's content probing is name-independent for everything but HLS. The pin is
an end-to-end transcode through the real staging stage, so a playlist served
over HTTP is staged, named, and read by ffmpeg in one test.
