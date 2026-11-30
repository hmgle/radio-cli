use super::{error, feed};
use crate::{
    config::Config,
    error::{DomainError, ErrorCode},
};
use anyhow::Result;
use reqwest::Url;
use scraper::{Html, Selector};
use std::{
    io::{BufReader, Read},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

#[derive(Clone)]
pub(crate) struct Track {
    pub show: String,
    pub title: String,
    pub url: String,
}

impl Track {
    pub fn display_title(&self) -> String {
        if self.show.is_empty() {
            self.title.clone()
        } else {
            format!("{} — {}", self.show, self.title)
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

pub(crate) fn resolve(
    config: &Config,
    target: &str,
    stop: &AtomicBool,
) -> Result<Option<Vec<Track>>> {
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
    if !page && !matches!(ext.as_str(), "rss" | "atom" | "xml") {
        let response = client
            .head(url.clone())
            .timeout(Duration::from_secs(5))
            .send();
        if stop.load(Ordering::Relaxed) {
            return Err(DomainError::new(ErrorCode::Cancelled).into());
        }
        let is_xml = response
            .ok()
            .filter(|r| r.status().is_success())
            .is_some_and(|r| {
                let mime = r
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                matches!(
                    mime.as_str(),
                    "application/rss+xml" | "application/atom+xml" | "application/xml" | "text/xml"
                )
            });
        if !is_xml {
            return Ok(None);
        }
    }
    let response = client.get(url).send().map_err(feed::network_error)?;
    if !response.status().is_success() {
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
        return Ok(Some(vec![parse_page(&html, &base)?]));
    }
    let reader = BufReader::new(response.take(feed::PLAY_LIMIT + 1));
    Ok(feed::parse_reader(reader, &base, Some(stop))?.map(|p| {
        p.episodes
            .into_iter()
            .map(|e| Track {
                show: p.feed.title.clone(),
                title: e.title,
                url: e.url,
            })
            .collect()
    }))
}

fn parse_page(html: &str, base: &Url) -> Result<Track> {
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
    Ok(Track {
        show: show.to_owned(),
        title: title.to_owned(),
        url: url.into(),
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
        assert_eq!(track.display_title(), "Show — Title");
        assert_eq!(track.url, "https://www.xiaoyuzhoufm.com/track");
        let html = format!(
            "{schema}<meta property='og:audio' content='https://audio.test/one?a=b&amp;c=d'><meta property='og:title' content='OG'>"
        );
        let track = parse_page(&html, &page).unwrap();
        assert_eq!(track.url, "https://audio.test/one?a=b&c=d");
        assert_eq!(track.display_title(), "Show — OG");
        assert!(parse_page("<meta property='og:audio' content='file:///bad'>", &page).is_err());
    }
}
