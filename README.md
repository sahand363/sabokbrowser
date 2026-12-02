<p align="center">
  <img src="assets/icon.png" width="128" alt="Sabok Browser icon">
</p>

<h1 align="center">Sabok Browser</h1>

<p align="center">
  A tiny Windows browser that spots video and music on any page and saves it with one click.<br>
  Rust + WebView2 · MIT
</p>

---

## Features
- **Tabs**: `Ctrl+T` new tab, `Ctrl+W` close, `Ctrl+Tab` / `Ctrl+Shift+Tab` switch, middle-click to close. Links that open a new window open in a new tab.
- **Lightweight**: uses the WebView2 (Microsoft Edge) engine that ships with Windows 10/11, so the exe stays small.
- **Detects media automatically**: every network response is checked (iframes included). Video, audio and HLS (`.m3u8`) streams show up in the side panel.
- **Right-click a video → "Save this video"**: saves exactly what is playing, even on players that stream through `blob:` URLs.
- **Skip the ad**: items that are still streaming are marked "● playing". Press **Refresh** after an ad and only what is playing now stays in the list.
- **YouTube**: opens and plays like normal Edge (fullscreen works). The video you are watching appears in the panel and is saved with [yt-dlp](https://github.com/yt-dlp/yt-dlp). On first use Sabok fetches yt-dlp and [Deno](https://deno.com) (the JavaScript runtime yt-dlp needs for YouTube) into `%LOCALAPPDATA%\Sabok`, and keeps yt-dlp updated weekly. If you are signed in to YouTube inside Sabok, your session is passed to yt-dlp, which avoids most "confirm you're not a bot" errors.
- **HLS**: picks the best quality, decrypts AES-128, joins segments, and remuxes to `.mp4` when ffmpeg is available.
- **Choose your folder**: default is your real Downloads folder `\Sabok`; change it from the panel footer. Clicking a finished item opens Explorer with the file selected.

## Optional helpers
Put these next to `sabok.exe` (or on PATH):
- `ffmpeg.exe`: needed for YouTube above 360p (merging video + audio) and for turning HLS `.ts` into `.mp4`.
- `yt-dlp.exe`, `deno.exe`: fetched automatically into `%LOCALAPPDATA%\Sabok` if missing.

## Limits
- DRM-protected content (Netflix, Spotify, Disney+, Widevine/SAMPLE-AES) can't be saved.
- DASH (`.mpd`) is detected but not downloaded yet.
- Google may refuse sign-in inside embedded browsers; YouTube playback and saving work without signing in.

## Build
```
cargo build --release
```
Output: `target\release\sabok.exe`. Every push builds the exe on GitHub Actions (see the Actions tab → artifact `sabok-windows-x64`).

Usage: `sabok.exe [url]`

Repo: https://github.com/sahand363/sabokbrowser
