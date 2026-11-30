use super::{error, feed};
use crate::{
    config::Config,
    error::{DomainError, ErrorCode},
};
use anyhow::Result;
use reqwest::Url;
use scraper::{Html, Selector};
use std::{
    io::{BufRead, BufReader, Cursor, Read},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

pub(crate) struct Playlist {
    pub show: String,
    pub tracks: Vec<Track>,
}

pub(crate) struct Track {
    pub title: String,
    pub url: String,
}

impl Playlist {
    pub fn display_title(&self, track: &Track) -> String {
        if self.show.is_empty() {
            track.title.clone()
        } else {
            format!("{} — {}", self.show, track.title)
        }
    }
}

fn episode_page(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some("xiaoyuzhoufm.com" | "www.xiaoyuzhoufm.com")
    ) && url
        .path()
        .trim_end_matches('/')
        .strip_prefix("/episode/")
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

fn audio_or_video(response: &reqwest::blocking::Response) -> bool {
    let mime = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    mime.starts_with("audio/") || mime.starts_with("video/")
}

pub(crate) fn resolve(
    config: &Config,
    target: &str,
    stop: &AtomicBool,
) -> Result<Option<Playlist>> {
    let Ok(url) = feed::url(target, None) else {
        return Ok(None);
    };
    let page = episode_page(&url);
    let ext = std::path::Path::new(url.path())
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !page
        && matches!(
            ext.as_str(),
            "mp3"
                | "aac"
                | "m4a"
                | "mp4"
                | "oga"
                | "ogg"
                | "opus"
                | "flac"
                | "wav"
                | "webm"
                | "m3u"
                | "m3u8"
                | "pls"
                | "mpd"
        )
    {
        return Ok(None);
    }
    let client = feed::client(config)?;
    let explicit = page || matches!(ext.as_str(), "rss" | "atom" | "xml");
    if !page {
        let head = client
            .head(url.clone())
            .timeout(Duration::from_secs(
                config.settings.request_timeout_secs.min(5),
            ))
            .send();
        if stop.load(Ordering::Relaxed) {
            return Err(DomainError::new(ErrorCode::Cancelled).into());
        }
        if head.is_ok_and(|r| r.status().is_success() && audio_or_video(&r)) {
            return Ok(None);
        }
    }
    let result = client.get(url).send();
    if stop.load(Ordering::Relaxed) {
        return Err(DomainError::new(ErrorCode::Cancelled).into());
    }
    let response = match result {
        Ok(r) => r,
        Err(_) if !explicit => return Ok(None),
        Err(e) => return Err(feed::network_error(e)),
    };
    if !response.status().is_success() {
        if !explicit {
            return Ok(None);
        }
        return Err(error(&format!(
            "{} {}",
            crate::t!("podcast_http"),
            response.status().as_u16()
        )));
    }
    let base = response.url().clone();
    if page {
        const PAGE_LIMIT: u64 = 2 << 20;
        let mut html = String::new();
        response.take(PAGE_LIMIT + 1).read_to_string(&mut html)?;
        if html.len() as u64 > PAGE_LIMIT {
            return Err(error(crate::t!("podcast_limit")));
        }
        return Ok(Some(parse_page(&html, &base)?));
    }
    if audio_or_video(&response) {
        return Ok(None);
    }
    let mut reader = BufReader::new(response.take(feed::PLAY_LIMIT + 1));
    let Some(prefix) = feed_prefix(&mut reader).unwrap_or_default() else {
        return Ok(None);
    };
    let reader = Cursor::new(prefix).chain(reader);
    Ok(
        feed::parse_reader(reader, &base, Some(stop))?.map(|p| Playlist {
            show: crate::clean_text(&p.feed.title),
            tracks: p
                .episodes
                .into_iter()
                .map(|e| Track {
                    title: crate::clean_text(&e.title),
                    url: e.url,
                })
                .collect(),
        }),
    )
}

// Inspect only the prolog and root. Replay these bytes to the feed parser so a
// redirect, expiring URL, or server without HEAD support needs just one GET.
fn feed_prefix(reader: &mut impl BufRead) -> Result<Option<Vec<u8>>> {
    use quick_xml::events::Event;
    let mut input = reader.take(16 * 1024);
    let mut prefix = Vec::new();
    if input
        .fill_buf()?
        .iter()
        .find(|b| !b.is_ascii_whitespace())
        .is_some_and(|b| !matches!(b, b'<' | 0xef))
    {
        return Ok(None);
    }
    while input.read_until(b'>', &mut prefix)? > 0 {
        let mut xml = quick_xml::Reader::from_reader(prefix.as_slice());
        loop {
            match xml.read_event() {
                Ok(Event::Start(e) | Event::Empty(e)) => {
                    return Ok(matches!(e.local_name().as_ref(), "rss" | "feed").then_some(prefix));
                }
                Ok(Event::Text(t)) if !t.as_ref().trim().is_empty() => return Ok(None),
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
        }
    }
    Ok(None)
}

fn parse_page(html: &str, base: &Url) -> Result<Playlist> {
    let doc = Html::parse_document(html);
    let meta = |selector| {
        doc.select(&Selector::parse(selector).unwrap())
            .find_map(|el| el.attr("content").filter(|s| !s.trim().is_empty()))
    };
    let schema: serde_json::Value = doc
        .select(&Selector::parse("script[name='schema:podcast-show']").unwrap())
        .find_map(|el| {
            let raw = el.text().collect::<String>();
            serde_json::from_str(&raw)
                .ok()
                .or_else(|| serde_json::from_str(&quick_xml::escape::unescape(&raw).ok()?).ok())
        })
        .unwrap_or_default();
    let url = [
        meta("meta[property='og:audio']"),
        schema
            .pointer("/associatedMedia/contentUrl")
            .and_then(|v| v.as_str()),
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.trim().is_empty())
    .find_map(|s| feed::url(s, Some(base)).ok())
    .ok_or_else(|| error(crate::t!("podcast_page_no_audio")))?;
    let title = meta("meta[property='og:title']")
        .or_else(|| schema["name"].as_str())
        .unwrap_or(base.path());
    let show = schema
        .pointer("/partOfSeries/name")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    Ok(Playlist {
        show: crate::clean_text(show),
        tracks: vec![Track {
            title: crate::clean_text(title),
            url: url.into(),
        }],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xiaoyuzhou_matches_episode_share_links_and_resolves_page_audio() {
        let page = Url::parse("https://www.xiaoyuzhoufm.com/episode/abc?share=1").unwrap();
        assert!(episode_page(&page));
        assert!(!episode_page(
            &Url::parse("https://xiaoyuzhoufm.com.example/episode/abc").unwrap()
        ));
        assert!(!episode_page(&page.join("/episode/").unwrap()));
        let schema = r#"<script name="schema:podcast-show">{"name":"Title","associatedMedia":{"contentUrl":"/track"},"partOfSeries":{"name":"Show"}}</script>"#;
        let track = parse_page(schema, &page).unwrap();
        assert_eq!(track.display_title(&track.tracks[0]), "Show — Title");
        assert_eq!(track.tracks[0].url, "https://www.xiaoyuzhoufm.com/track");
        let html = format!(
            "{schema}<meta property='og:audio' content='https://audio.test/one?a=b&amp;c=d'><meta property='og:title' content='OG'>"
        );
        let track = parse_page(&html, &page).unwrap();
        assert_eq!(track.tracks[0].url, "https://audio.test/one?a=b&c=d");
        assert_eq!(track.display_title(&track.tracks[0]), "Show — OG");
        assert!(parse_page("<meta property='og:audio' content='file:///bad'>", &page).is_err());
    }
}
