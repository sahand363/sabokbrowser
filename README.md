# Sabok Browser

A tiny Windows browser (Rust + WebView2) that spots video and audio on any page and saves them.

## How it works
- Uses the WebView2 engine that ships with Windows 10/11, so the exe stays small.
- Listens to every network response (`WebResourceResponseReceived`, iframes included) and flags
  `video/*`, `audio/*`, HLS (`.m3u8`) and DASH (`.mpd`) by content type or extension.
- Segments (`.ts`, `.m4s`) and tiny clips (<150 KB) are ignored; chunked streams are merged into one entry.
- Click "ذخیره" in the side panel to save into `Downloads\Sabok`.
  - Direct files are streamed with the page's Referer/Cookie/User-Agent.
  - HLS: picks the best quality, downloads all segments, decrypts AES-128, joins them.
    If `ffmpeg.exe` is on PATH or next to `sabok.exe`, the `.ts` is remuxed to `.mp4`.

## Limits
- DRM-protected content (Netflix, Spotify, Disney+, SAMPLE-AES/Widevine) cannot be saved.
- DASH (`.mpd`) is detected but not downloaded yet.
- YouTube: separate video/audio streams; may be throttled.

## Build
```
cargo build --release
```
Output: `target\release\sabok.exe`. Or push to GitHub: the included workflow builds the exe as an artifact.

Usage: `sabok.exe [url]`

Repo: https://github.com/sahand363/sabokbrowser
