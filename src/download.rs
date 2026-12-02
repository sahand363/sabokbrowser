//! Saves a detected media item to disk: plain files are streamed,
//! HLS playlists are fetched segment by segment (AES-128 handled) and joined.

use crate::media::{Kind, Media};
use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

/// (percent 0..=100 or negative when unknown, bytes written)
pub type Progress<'a> = &'a dyn Fn(f64, u64);

pub fn client(headers: &[(String, String)]) -> Result<reqwest::blocking::Client, String> {
    let mut map = reqwest::header::HeaderMap::new();
    for (k, v) in headers {
        let lk = k.to_ascii_lowercase();
        // "x-sabok-*" entries are private notes (e.g. a cookies file), never sent.
        if !matches!(lk.as_str(), "referer" | "origin" | "cookie" | "user-agent" | "accept-language" | "authorization") {
            continue;
        }
        if let (Ok(n), Ok(val)) = (
            reqwest::header::HeaderName::from_bytes(lk.as_bytes()),
            reqwest::header::HeaderValue::from_str(v),
        ) {
            map.insert(n, val);
        }
    }
    if !map.contains_key("user-agent") {
        map.insert(
            "user-agent",
            reqwest::header::HeaderValue::from_static(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36 Edg/131.0",
            ),
        );
    }
    reqwest::blocking::Client::builder()
        .default_headers(map)
        .connect_timeout(Duration::from_secs(20))
        .timeout(None::<Duration>)
        .build()
        .map_err(|e| e.to_string())
}

pub fn unique_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let mut p = dir.join(format!("{stem}.{ext}"));
    let mut n = 2;
    while p.exists() {
        p = dir.join(format!("{stem} ({n}).{ext}"));
        n += 1;
    }
    p
}

pub fn run(m: &Media, dir: &Path, progress: Progress) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let c = client(&m.headers)?;
    let stem = crate::media::safe_name(&m.title);
    match m.kind {
        Kind::Video | Kind::Audio => direct(&c, m, dir, &stem, progress),
        Kind::Hls => hls(&c, &m.url, dir, &stem, progress),
        Kind::Dash => Err("DASH (.mpd) streams are not supported yet".into()),
        Kind::Youtube => {
            let cookies = m.headers.iter().find(|(k, _)| k == "x-sabok-cookies").map(|(_, v)| v.as_str());
            let r = youtube(&m.url, dir, cookies, progress);
            if let Some(c) = cookies {
                let _ = std::fs::remove_file(c);
            }
            r
        }
    }
}

fn direct(c: &reqwest::blocking::Client, m: &Media, dir: &Path, stem: &str, progress: Progress) -> Result<PathBuf, String> {
    let mut resp = c.get(&m.url).send().map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("server answered {}", resp.status()));
    }
    let total = resp.content_length().or(m.size);
    let path = unique_path(dir, stem, &m.ext);
    let part = path.with_extension(format!("{}.part", m.ext));
    let mut f = File::create(&part).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut done = 0u64;
    let mut last = Instant::now();
    loop {
        let n = resp.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        done += n as u64;
        if last.elapsed() > Duration::from_millis(250) {
            last = Instant::now();
            progress(total.map(|t| done as f64 * 100.0 / t as f64).unwrap_or(-1.0), done);
        }
    }
    drop(f);
    std::fs::rename(&part, &path).map_err(|e| e.to_string())?;
    progress(100.0, done);
    Ok(path)
}

fn get_text(c: &reqwest::blocking::Client, url: &str) -> Result<String, String> {
    let r = c.get(url).send().map_err(|e| e.to_string())?;
    if !r.status().is_success() {
        return Err(format!("playlist: server answered {}", r.status()));
    }
    r.text().map_err(|e| e.to_string())
}

fn get_bytes(c: &reqwest::blocking::Client, url: &str) -> Result<Vec<u8>, String> {
    let mut err = String::new();
    for attempt in 0..4 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(600 * attempt));
        }
        match c.get(url).send() {
            Ok(r) if r.status().is_success() => match r.bytes() {
                Ok(b) => return Ok(b.to_vec()),
                Err(e) => err = e.to_string(),
            },
            Ok(r) => err = format!("server answered {}", r.status()),
            Err(e) => err = e.to_string(),
        }
    }
    Err(err)
}

fn attrs(line: &str) -> HashMap<String, String> {
    // Parses KEY=VALUE,KEY="quoted, value" lists.
    let mut out = HashMap::new();
    let body = line.splitn(2, ':').nth(1).unwrap_or("");
    let mut key = String::new();
    let mut val = String::new();
    let (mut in_key, mut quoted) = (true, false);
    for ch in body.chars() {
        match ch {
            '=' if in_key => in_key = false,
            '"' if !in_key => quoted = !quoted,
            ',' if !quoted => {
                out.insert(key.trim().to_ascii_uppercase(), val.clone());
                key.clear();
                val.clear();
                in_key = true;
            }
            _ if in_key => key.push(ch),
            _ => val.push(ch),
        }
    }
    if !key.is_empty() {
        out.insert(key.trim().to_ascii_uppercase(), val);
    }
    out
}

fn join(base: &str, rel: &str) -> Result<String, String> {
    url::Url::parse(base)
        .and_then(|b| b.join(rel.trim()))
        .map(|u| u.to_string())
        .map_err(|e| e.to_string())
}

#[derive(Clone)]
struct Key {
    uri: String,
    iv: Option<[u8; 16]>,
}

fn parse_iv(s: &str) -> Option<[u8; 16]> {
    let h = s.trim_start_matches("0x").trim_start_matches("0X");
    let h = format!("{h:0>32}");
    let mut iv = [0u8; 16];
    for i in 0..16 {
        iv[i] = u8::from_str_radix(&h[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(iv)
}

fn hls(c: &reqwest::blocking::Client, url: &str, dir: &Path, stem: &str, progress: Progress) -> Result<PathBuf, String> {
    let mut playlist_url = url.to_string();
    let mut text = get_text(c, &playlist_url)?;

    // Master playlist: pick the highest-bandwidth variant.
    if text.contains("#EXT-X-STREAM-INF") {
        let mut best: Option<(u64, String)> = None;
        let mut lines = text.lines();
        while let Some(l) = lines.next() {
            if l.starts_with("#EXT-X-STREAM-INF") {
                let bw = attrs(l).get("BANDWIDTH").and_then(|b| b.parse().ok()).unwrap_or(0);
                if let Some(uri) = lines.by_ref().find(|x| !x.trim().is_empty() && !x.starts_with('#')) {
                    if best.as_ref().map_or(true, |(b, _)| bw > *b) {
                        best = Some((bw, uri.to_string()));
                    }
                }
            }
        }
        let (_, uri) = best.ok_or("empty master playlist")?;
        playlist_url = join(&playlist_url, &uri)?;
        text = get_text(c, &playlist_url)?;
    }

    let mut seq: u64 = 0;
    let mut key: Option<Key> = None;
    let mut map_uri: Option<String> = None;
    let mut segs: Vec<(String, Option<Key>, u64)> = Vec::new();
    for l in text.lines().map(str::trim) {
        if let Some(v) = l.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            seq = v.trim().parse().unwrap_or(0);
        } else if l.starts_with("#EXT-X-KEY") {
            let a = attrs(l);
            match a.get("METHOD").map(|s| s.as_str()).unwrap_or("NONE") {
                "NONE" => key = None,
                "AES-128" => {
                    let uri = join(&playlist_url, a.get("URI").ok_or("key without URI")?)?;
                    key = Some(Key { uri, iv: a.get("IV").and_then(|s| parse_iv(s)) });
                }
                _ => return Err("this stream is DRM-protected (SAMPLE-AES) and can't be saved".into()),
            }
        } else if l.starts_with("#EXT-X-MAP") {
            if let Some(u) = attrs(l).get("URI") {
                map_uri = Some(join(&playlist_url, u)?);
            }
        } else if !l.is_empty() && !l.starts_with('#') {
            segs.push((join(&playlist_url, l)?, key.clone(), seq));
            seq += 1;
        }
    }
    if segs.is_empty() {
        return Err("no segments in playlist (live stream not started?)".into());
    }

    let fmp4 = map_uri.is_some();
    let ext = if fmp4 { "mp4" } else { "ts" };
    let path = unique_path(dir, stem, ext);
    let part = path.with_extension(format!("{ext}.part"));
    let mut f = File::create(&part).map_err(|e| e.to_string())?;
    if let Some(m) = &map_uri {
        f.write_all(&get_bytes(c, m)?).map_err(|e| e.to_string())?;
    }

    let mut keys: HashMap<String, Vec<u8>> = HashMap::new();
    let mut done = 0u64;
    let total = segs.len();
    for (i, (u, k, sn)) in segs.iter().enumerate() {
        let mut data = get_bytes(c, u).map_err(|e| format!("segment {}: {e}", i + 1))?;
        if let Some(k) = k {
            if !keys.contains_key(&k.uri) {
                keys.insert(k.uri.clone(), get_bytes(c, &k.uri)?);
            }
            let kb = &keys[&k.uri];
            if kb.len() != 16 {
                return Err("bad AES key length".into());
            }
            let iv = k.iv.unwrap_or_else(|| {
                let mut iv = [0u8; 16];
                iv[8..].copy_from_slice(&sn.to_be_bytes());
                iv
            });
            let dec = Aes128CbcDec::new(kb.as_slice().into(), &iv.into());
            let n = dec
                .decrypt_padded_mut::<Pkcs7>(&mut data)
                .map_err(|_| "decrypt failed")?
                .len();
            data.truncate(n);
        }
        f.write_all(&data).map_err(|e| e.to_string())?;
        done += data.len() as u64;
        progress((i + 1) as f64 * 100.0 / total as f64, done);
    }
    drop(f);
    std::fs::rename(&part, &path).map_err(|e| e.to_string())?;

    // Turn .ts into .mp4 if ffmpeg is available; otherwise keep .ts (plays in VLC/MPC).
    if !fmp4 {
        if let Some(mp4) = remux_to_mp4(&path, dir, stem) {
            return Ok(mp4);
        }
    }
    Ok(path)
}

/// Where Sabok keeps its own files (WebView2 profile, config, yt-dlp).
pub fn data_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Sabok")
}

/// Looks for a helper exe next to sabok.exe, then in Sabok's data folder.
fn local_tool(name: &str) -> Option<PathBuf> {
    let beside = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join(name)));
    [beside, Some(data_dir().join(name))].into_iter().flatten().find(|p| p.exists())
}

fn hidden(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

fn on_path(program: &str) -> bool {
    hidden(program).arg("--version").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
        .status().map(|s| s.success()).unwrap_or(false)
}

fn ffmpeg_cmd() -> std::process::Command {
    match local_tool("ffmpeg.exe") {
        Some(p) => hidden(p),
        None => hidden("ffmpeg"),
    }
}

fn ffmpeg_available() -> bool {
    local_tool("ffmpeg.exe").is_some() || hidden("ffmpeg").arg("-version").stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

const YTDLP_URL: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe";
const DENO_URL: &str = "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip";

/// Downloads `url` to `target`, reporting progress scaled into [from, to] percent.
fn fetch_to(url: &str, target: &Path, progress: Progress, from: f64, to: f64) -> Result<(), String> {
    let c = client(&[])?;
    let mut resp = c.get(url).send().map_err(|e| format!("{url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("{url}: {}", resp.status()));
    }
    let total = resp.content_length();
    let part = target.with_extension("part");
    let mut f = File::create(&part).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut done = 0u64;
    loop {
        let n = resp.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        done += n as u64;
        progress(total.map(|t| from + done as f64 * (to - from) / t as f64).unwrap_or(-1.0), done);
    }
    drop(f);
    let _ = std::fs::remove_file(target);
    std::fs::rename(&part, target).map_err(|e| e.to_string())
}

/// Finds yt-dlp, downloading it once into Sabok's data folder when missing,
/// and updating our own copy once a week (YouTube changes often).
fn ensure_ytdlp(progress: Progress) -> Result<PathBuf, String> {
    if let Some(p) = local_tool("yt-dlp.exe") {
        let old = std::fs::metadata(&p).and_then(|m| m.modified()).ok()
            .and_then(|t| t.elapsed().ok())
            .map_or(false, |age| age > Duration::from_secs(7 * 24 * 3600));
        if old && p.starts_with(data_dir()) {
            let _ = hidden(&p).arg("-U").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
            if let Ok(f) = File::options().append(true).open(&p) {
                let _ = f.set_modified(std::time::SystemTime::now());
            }
        }
        return Ok(p);
    }
    if on_path("yt-dlp") {
        return Ok(PathBuf::from("yt-dlp"));
    }
    let dir = data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let target = dir.join("yt-dlp.exe");
    fetch_to(YTDLP_URL, &target, progress, 0.0, 10.0)?;
    Ok(target)
}

/// yt-dlp needs a JavaScript runtime (Deno) to solve YouTube's challenges.
/// Fetched once (about 40 MB) and unpacked with Windows' built-in tar.
fn ensure_deno(progress: Progress) -> Option<PathBuf> {
    if let Some(p) = local_tool("deno.exe") {
        return Some(p);
    }
    if on_path("deno") {
        return None; // yt-dlp finds it on PATH by itself
    }
    let dir = data_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let zip = dir.join("deno.zip");
    fetch_to(DENO_URL, &zip, progress, 10.0, 25.0).ok()?;
    let ok = hidden("tar").arg("-xf").arg(&zip).arg("-C").arg(&dir).status().map(|s| s.success()).unwrap_or(false);
    let _ = std::fs::remove_file(&zip);
    let exe = dir.join("deno.exe");
    (ok && exe.exists()).then_some(exe)
}

/// Turns yt-dlp's English errors into a short Persian hint.
fn explain_ytdlp(err: &str) -> String {
    let e = err.to_ascii_lowercase();
    let hint = if e.contains("sign in to confirm") || e.contains("not a bot") {
        "یوتیوب درخواست رو ربات تشخیص داد. توی همین Sabok وارد حساب یوتیوب/گوگل شو و دوباره ذخیره کن، یا آی‌پی/VPN رو عوض کن."
    } else if e.contains("requested format is not available") {
        "این کیفیت در دسترس نیست. ffmpeg.exe رو کنار sabok.exe بذار تا کیفیت بالا هم بیاد."
    } else if e.contains("private video") || e.contains("members-only") || e.contains("join this channel") {
        "این ویدیو خصوصی یا مخصوص اعضاست؛ باید داخل Sabok با حسابی که دسترسی داره وارد شی."
    } else if e.contains("age") && e.contains("confirm") {
        "ویدیو محدودیت سنی داره؛ داخل Sabok وارد حساب گوگل شو."
    } else if e.contains("http error 403") {
        "یوتیوب دسترسی رو بست (403). چند دقیقه بعد دوباره امتحان کن؛ yt-dlp هم خودکار به‌روز می‌شه."
    } else if e.contains("unable to download") || e.contains("timed out") || e.contains("connection") {
        "اتصال قطع شد. اینترنت/VPN رو چک کن و دوباره بزن."
    } else {
        ""
    };
    let short: String = err.trim_start_matches("ERROR:").trim().chars().take(180).collect();
    if hint.is_empty() { short } else { format!("{hint} ({short})") }
}

/// Saves a YouTube page with yt-dlp (best video + best audio when ffmpeg is around).
/// `cookies` is a Netscape cookies.txt exported from Sabok's own profile, so a
/// signed-in session (and its "not a bot" standing) carries over.
fn youtube(page: &str, dir: &Path, cookies: Option<&str>, progress: Progress) -> Result<PathBuf, String> {
    use std::io::BufRead;
    let ytdlp = ensure_ytdlp(progress)?;
    let deno = ensure_deno(progress);
    let ff = ffmpeg_available();
    let format = if ff { "bv*[ext=mp4]+ba[ext=m4a]/bv*+ba/b" } else { "b[ext=mp4]/b" };
    let mut cmd = hidden(&ytdlp);
    cmd.args(["--no-playlist", "--newline", "--encoding", "utf-8", "--no-mtime", "--no-warnings", "-f", format])
        .args(["--merge-output-format", "mp4"])
        .args(["--progress-template", "download:SABOK %(progress._percent_str)s|%(progress.downloaded_bytes)s"])
        .args(["--print", "after_move:SABOKFILE %(filepath)s"])
        .arg("-o")
        .arg(dir.join("%(title).150B [%(id)s].%(ext)s"));
    if let Some(d) = &deno {
        cmd.arg("--js-runtimes").arg(format!("deno:{}", d.display()));
    }
    if let Some(c) = cookies {
        cmd.arg("--cookies").arg(c);
    }
    if let Some(f) = local_tool("ffmpeg.exe") {
        cmd.arg("--ffmpeg-location").arg(f);
    }
    cmd.arg(page)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("can't start yt-dlp: {e}"))?;
    let stderr = child.stderr.take();
    let err_thread = std::thread::spawn(move || {
        let mut tail = Vec::new();
        if let Some(e) = stderr {
            for line in std::io::BufReader::new(e).split(b'\n').flatten() {
                tail.push(String::from_utf8_lossy(&line).trim().to_string());
                if tail.len() > 30 {
                    tail.remove(0);
                }
            }
        }
        tail
    });
    let mut file: Option<PathBuf> = None;
    let mut parts = 0u32; // video and audio are downloaded one after the other
    let mut last_pct = 0.0;
    if let Some(out) = child.stdout.take() {
        for line in std::io::BufReader::new(out).split(b'\n').flatten() {
            let line = String::from_utf8_lossy(&line).trim().to_string();
            if let Some(rest) = line.strip_prefix("SABOK ") {
                let (pct, bytes) = rest.split_once('|').unwrap_or((rest, ""));
                let pct: f64 = pct.trim().trim_end_matches('%').trim().parse().unwrap_or(-1.0);
                if pct >= 0.0 && pct + 5.0 < last_pct {
                    parts += 1;
                }
                if pct >= 0.0 {
                    last_pct = pct;
                }
                let overall = if pct < 0.0 { -1.0 } else if ff { (parts.min(1) as f64 * 50.0 + pct / 2.0).min(99.0) } else { pct.min(99.0) };
                progress(overall, bytes.trim().parse().unwrap_or(0));
            } else if let Some(p) = line.strip_prefix("SABOKFILE ") {
                file = Some(PathBuf::from(p.trim()));
            }
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let tail = err_thread.join().unwrap_or_default();
    if !status.success() {
        let msg = tail.iter().find(|l| l.starts_with("ERROR")).cloned().or_else(|| tail.last().cloned());
        return Err(explain_ytdlp(&msg.unwrap_or_else(|| "yt-dlp failed".into())));
    }
    progress(100.0, 0);
    file.ok_or_else(|| "yt-dlp finished but reported no file".into())
}

fn remux_to_mp4(ts: &Path, dir: &Path, stem: &str) -> Option<PathBuf> {
    let out = unique_path(dir, stem, "mp4");
    let ok = ffmpeg_cmd()
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(ts)
        .args(["-c", "copy", "-bsf:a", "aac_adtstoasc"])
        .arg(&out)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        let _ = std::fs::remove_file(ts);
        Some(out)
    } else {
        let _ = std::fs::remove_file(&out);
        None
    }
}
