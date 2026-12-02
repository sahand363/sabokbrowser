//! Decides whether a network response is a piece of media worth offering to save.

use serde::Serialize;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Video,
    Audio,
    Hls,
    Dash,
    /// A YouTube page, saved through yt-dlp.
    Youtube,
}

#[derive(Clone, Debug, Serialize)]
pub struct Media {
    pub id: u64,
    pub url: String,
    pub kind: Kind,
    pub mime: String,
    pub size: Option<u64>,
    pub title: String,
    pub host: String,
    pub ext: String,
    #[serde(skip)]
    pub headers: Vec<(String, String)>,
}

const VIDEO_EXT: &[&str] = &["mp4", "webm", "mkv", "mov", "m4v", "flv", "avi", "3gp"];
const AUDIO_EXT: &[&str] = &["mp3", "m4a", "aac", "ogg", "oga", "opus", "wav", "flac", "weba"];

/// Query params that differ between chunks of the same stream (YouTube style).
const CHUNK_PARAMS: &[&str] = &["range", "rn", "rbuf", "ump", "srfvp", "cpn", "pot"];

pub struct Response<'a> {
    pub url: &'a str,
    pub status: i32,
    pub content_type: &'a str,
    pub content_length: Option<u64>,
    pub content_range_total: Option<u64>,
}

pub struct Detected {
    pub key: String,
    pub url: String,
    pub kind: Kind,
    pub mime: String,
    pub size: Option<u64>,
    pub ext: String,
}

fn path_ext(u: &url::Url) -> String {
    u.path()
        .rsplit('/')
        .next()
        .and_then(|f| f.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()))
        .unwrap_or_default()
}

fn ext_for_mime(mime: &str) -> &'static str {
    match mime {
        m if m.contains("webm") && m.starts_with("audio") => "weba",
        m if m.contains("webm") => "webm",
        m if m.contains("mpeg") && m.starts_with("audio") => "mp3",
        m if m.starts_with("audio/mp4") || m.contains("aac") => "m4a",
        m if m.contains("ogg") => "ogg",
        m if m.contains("wav") => "wav",
        m if m.contains("flac") => "flac",
        m if m.contains("quicktime") => "mov",
        m if m.contains("matroska") => "mkv",
        m if m.contains("x-flv") => "flv",
        m if m.starts_with("audio") => "m4a",
        _ => "mp4",
    }
}

pub fn detect(r: &Response) -> Option<Detected> {
    if !(r.status == 200 || r.status == 206) {
        return None;
    }
    let mut u = url::Url::parse(r.url).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    let ct = r.content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let ext = path_ext(&u);
    let host = u.host_str().unwrap_or("").to_string();
    // YouTube's raw streams are split and throttled; the page itself is offered instead (yt-dlp).
    if host.ends_with("googlevideo.com") {
        return None;
    }

    // YouTube-like chunked streams: the real format sits in a `mime=` query param.
    let q: HashMap<String, String> = u.query_pairs().into_owned().collect();
    let googlevideo = host.ends_with("googlevideo.com") && u.path().contains("videoplayback");
    let qmime = q.get("mime").cloned().unwrap_or_default().to_ascii_lowercase();

    let (kind, mime) = if ct.contains("mpegurl") || ext == "m3u8" {
        (Kind::Hls, "application/x-mpegurl".to_string())
    } else if ct.contains("dash+xml") || ext == "mpd" {
        (Kind::Dash, "application/dash+xml".to_string())
    } else if googlevideo && !qmime.is_empty() {
        let k = if qmime.starts_with("audio") { Kind::Audio } else { Kind::Video };
        (k, qmime.clone())
    } else if ct == "video/mp2t" || ct == "video/iso.segment" || ext == "ts" || ext == "m4s" {
        // Single segment of an HLS/DASH stream; the playlist is what we want.
        return None;
    } else if ct.starts_with("video/") {
        (Kind::Video, ct.clone())
    } else if ct.starts_with("audio/") {
        (Kind::Audio, ct.clone())
    } else if VIDEO_EXT.contains(&ext.as_str()) && !ct.starts_with("text/") && !ct.contains("html") {
        (Kind::Video, format!("video/{ext}"))
    } else if AUDIO_EXT.contains(&ext.as_str()) && !ct.starts_with("text/") && !ct.contains("html") {
        (Kind::Audio, format!("audio/{ext}"))
    } else {
        return None;
    };

    let size = if googlevideo {
        q.get("clen").and_then(|v| v.parse().ok())
    } else {
        r.content_range_total.or(if r.status == 200 { r.content_length } else { None })
    };

    // Ignore tiny clips (UI sounds, preview loops) unless it is a playlist.
    if matches!(kind, Kind::Video | Kind::Audio) {
        if let Some(s) = size {
            if s < 150 * 1024 {
                return None;
            }
        }
    }

    // Strip chunk params so every piece of one stream maps to one entry,
    // and so the download fetches the whole file instead of one range.
    if googlevideo || q.keys().any(|k| CHUNK_PARAMS.contains(&k.as_str())) {
        let kept: Vec<(String, String)> = u
            .query_pairs()
            .into_owned()
            .filter(|(k, _)| !CHUNK_PARAMS.contains(&k.as_str()))
            .collect();
        u.query_pairs_mut().clear().extend_pairs(kept);
    }
    let url = u.to_string();

    let ext = match kind {
        Kind::Hls | Kind::Dash | Kind::Youtube => "mp4".to_string(),
        _ if (VIDEO_EXT.contains(&ext.as_str()) || AUDIO_EXT.contains(&ext.as_str())) && !googlevideo => ext,
        _ => ext_for_mime(&mime).to_string(),
    };

    let key = if googlevideo {
        // One entry per itag per video id.
        format!(
            "yt:{}:{}",
            q.get("id").cloned().unwrap_or_default(),
            q.get("itag").cloned().unwrap_or_default()
        )
    } else {
        url.clone()
    };

    Some(Detected { key, url, kind, mime, size, ext })
}

/// Make a string safe to use as a Windows file name.
pub fn safe_name(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if "<>:\"/\\|?*".contains(c) || c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = trimmed.trim_matches('.').trim();
    let mut out: String = trimmed.chars().take(120).collect();
    if out.is_empty() {
        out = "media".into();
    }
    out
}

/// True for a single HLS/DASH segment; used to tell which playlist is still playing.
pub fn is_segment(url: &str, content_type: &str) -> bool {
    let ct = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if ct == "video/mp2t" || ct == "video/iso.segment" {
        return true;
    }
    url::Url::parse(url)
        .map(|u| matches!(path_ext(&u).as_str(), "ts" | "m4s"))
        .unwrap_or(false)
}

/// Video id when the URL is a YouTube watch, shorts or youtu.be page.
pub fn youtube_id(page: &str) -> Option<String> {
    let u = url::Url::parse(page).ok()?;
    let host = u.host_str()?.trim_start_matches("www.").trim_start_matches("m.").to_string();
    if host == "youtu.be" {
        return u.path_segments()?.next().filter(|s| !s.is_empty()).map(String::from);
    }
    if host != "youtube.com" && host != "music.youtube.com" {
        return None;
    }
    if u.path() == "/watch" {
        return u.query_pairs().find(|(k, _)| k == "v").map(|(_, v)| v.into_owned());
    }
    let mut seg = u.path_segments()?;
    match seg.next()? {
        "shorts" | "live" | "embed" => seg.next().filter(|s| !s.is_empty()).map(String::from),
        _ => None,
    }
}

/// True for YouTube's own video traffic: used to show the YouTube item as playing.
pub fn is_youtube_stream(url: &str) -> bool {
    url::Url::parse(url)
        .map(|u| u.host_str().map_or(false, |h| h.ends_with("googlevideo.com")) && u.path().contains("videoplayback"))
        .unwrap_or(false)
}
