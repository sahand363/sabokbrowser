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

fn ffmpeg_cmd() -> std::process::Command {
    let exe_dir_ff = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("ffmpeg.exe")))
        .filter(|p| p.exists());
    let mut cmd = std::process::Command::new(exe_dir_ff.map(|p| p.into_os_string()).unwrap_or_else(|| "ffmpeg".into()));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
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
