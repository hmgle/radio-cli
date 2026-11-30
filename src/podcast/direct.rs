use super::{error, feed};
use crate::{
    config::Config,
    error::{DomainError, ErrorCode},
};
use anyhow::Result;
use bytes::{Buf, Bytes};
use reqwest::{Response, Url};
use scraper::{Html, Selector};
use std::{
    cell::Cell,
    io::{self, BufReader, Read},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::{
    runtime::Runtime,
    time::{Instant, timeout_at},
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

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

fn media_type(response: &Response) -> &str {
    response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
}

fn audio_or_video(response: &Response) -> bool {
    media_type(response)
        .split_once('/')
        .is_some_and(|(kind, _)| {
            kind.eq_ignore_ascii_case("audio") || kind.eq_ignore_ascii_case("video")
        })
}

fn declared_feed(response: &Response) -> bool {
    ["application/rss+xml", "application/atom+xml"]
        .iter()
        .any(|mime| media_type(response).eq_ignore_ascii_case(mime))
}

// Feed parsing uses std::io::Read. Bound network waits while sniffing, then
// continue reading the same response under reqwest's configured GET timeout.
struct Body<'a> {
    runtime: &'a Runtime,
    response: Response,
    chunk: Bytes,
    probe_deadline: Option<Instant>,
    feed_recognized: &'a Cell<bool>,
    probe_bytes_left: usize,
}

impl Read for Body<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let deadline = self.probe_deadline.filter(|_| !self.feed_recognized.get());
        let capacity = if deadline.is_some() {
            out.len().min(self.probe_bytes_left)
        } else {
            out.len()
        };
        if capacity == 0 {
            return Ok(0);
        }
        while self.chunk.is_empty() {
            let chunk = self.runtime.block_on(async {
                let read = self.response.chunk();
                match deadline {
                    Some(deadline) => timeout_at(deadline, read)
                        .await
                        .map_err(|_| io::ErrorKind::TimedOut)?,
                    None => read.await,
                }
                .map_err(io::Error::other)
            })?;
            let Some(chunk) = chunk else {
                return Ok(0);
            };
            self.chunk = chunk;
        }
        let n = capacity.min(self.chunk.len());
        if deadline.is_some() {
            self.probe_bytes_left -= n;
        }
        self.chunk.copy_to_slice(&mut out[..n]);
        Ok(n)
    }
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
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let request_timeout = Duration::from_secs(config.settings.request_timeout_secs);
    let client = reqwest::Client::builder()
        .user_agent(crate::USER_AGENT)
        .connect_timeout(Duration::from_secs(config.settings.connect_timeout_secs))
        .timeout(request_timeout)
        .redirect(feed::redirect_policy())
        .build()
        .map_err(feed::network_error)?;
    let mut head_declares_feed = false;
    if !page {
        let head = runtime.block_on(async {
            client
                .head(url.clone())
                .timeout(PROBE_TIMEOUT.min(request_timeout))
                .send()
                .await
        });
        if stop.load(Ordering::Relaxed) {
            return Err(DomainError::new(ErrorCode::Cancelled).into());
        }
        if let Ok(r) = head
            && r.status().is_success()
        {
            if audio_or_video(&r) {
                return Ok(None);
            }
            head_declares_feed = declared_feed(&r);
        }
    }
    let unclassified = !page && !head_declares_feed;
    let feed_suffix = matches!(ext.as_str(), "rss" | "atom");
    let probe_deadline =
        (unclassified && !feed_suffix).then(|| Instant::now() + PROBE_TIMEOUT.min(request_timeout));
    let result = runtime.block_on(async {
        let send = client.get(url).send();
        if let Some(deadline) = probe_deadline {
            timeout_at(deadline, send).await.ok()
        } else {
            Some(send.await)
        }
    });
    if stop.load(Ordering::Relaxed) {
        return Err(DomainError::new(ErrorCode::Cancelled).into());
    }
    let response = match result {
        Some(Ok(r)) => r,
        None => return Ok(None),
        Some(Err(_)) if unclassified => return Ok(None),
        Some(Err(e)) => return Err(feed::network_error(e)),
    };
    if !response.status().is_success() {
        if unclassified {
            return Ok(None);
        }
        return Err(error(&format!(
            "{} {}",
            crate::t!("podcast_http"),
            response.status().as_u16()
        )));
    }
    let base = response.url().clone();
    if !page && audio_or_video(&response) {
        return Ok(None);
    }
    let play = feed::DirectPlay {
        stop,
        feed_recognized: Cell::new(head_declares_feed || declared_feed(&response)),
    };
    let body = Body {
        runtime: &runtime,
        response,
        chunk: Bytes::new(),
        probe_deadline,
        feed_recognized: &play.feed_recognized,
        probe_bytes_left: 16 * 1024,
    };
    if page {
        const PAGE_LIMIT: u64 = 2 << 20;
        let mut html = String::new();
        body.take(PAGE_LIMIT + 1).read_to_string(&mut html)?;
        if html.len() as u64 > PAGE_LIMIT {
            return Err(error(crate::t!("podcast_limit")));
        }
        return Ok(Some(parse_page(&html, &base)?));
    }
    let reader = BufReader::new(body.take(feed::PLAY_LIMIT + 1));
    let parsed = feed::parse_reader(reader, &base, Some(&play));
    if stop.load(Ordering::Relaxed) {
        return Err(DomainError::new(ErrorCode::Cancelled).into());
    }
    match parsed {
        Err(_) if !play.feed_recognized.get() => Ok(None),
        result => Ok(result?.map(|p| Playlist {
            show: crate::clean_text(&p.feed.title),
            tracks: p
                .episodes
                .into_iter()
                .map(|e| Track {
                    title: crate::clean_text(&e.title),
                    url: e.url,
                })
                .collect(),
        })),
    }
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
    use std::io::Write;

    #[test]
    fn rejected_probes_for_unconfirmed_feeds_fall_back_to_playback() {
        let server = crate::test_support::Server::new(|request, stream| {
            if request.starts_with("HEAD /declared ") {
                crate::test_support::response(stream, 200, "application/rss+xml", b"");
            } else if request.starts_with("HEAD ") {
                crate::test_support::response(stream, 405, "text/plain", b"");
            } else {
                crate::test_support::response(stream, 403, "text/plain", b"");
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let stop = AtomicBool::new(false);
        for path in ["live", "live.xml", "live.rss", "live.atom"] {
            let url = format!("{}/{path}", server.url);
            assert!(resolve(&config, &url, &stop).unwrap().is_none(), "{path}");
        }
        let declared = format!("{}/declared", server.url);
        let err = resolve(&config, &declared, &stop)
            .err()
            .expect("declared feed error");
        assert!(err.to_string().contains("403"));
    }

    #[test]
    fn incomplete_bodies_fall_back_only_before_feed_recognition() {
        let server = crate::test_support::Server::new(|request, stream| {
            if request.starts_with("HEAD ") {
                crate::test_support::response(stream, 405, "text/plain", b"");
                return;
            }
            if request.starts_with("GET /empty") {
                crate::test_support::response(stream, 200, "application/octet-stream", b"");
                return;
            }
            let prefix = if request.starts_with("GET /confirmed") {
                "<rss>"
            } else {
                "<rs"
            };
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 80\r\nConnection: close\r\n\r\n{prefix}").unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let stop = AtomicBool::new(false);
        for ext in ["xml", "rss", "atom"] {
            for path in ["empty", "partial"] {
                let url = format!("{}/{path}.{ext}", server.url);
                assert!(resolve(&config, &url, &stop).unwrap().is_none(), "{url}");
            }
            let url = format!("{}/confirmed.{ext}", server.url);
            assert!(resolve(&config, &url, &stop).is_err(), "{url}");
        }
    }

    #[test]
    fn feed_suffix_allows_a_root_beyond_the_short_probe_budget() {
        let xml = format!(
            "<!--{}--><rss><channel><title>Show</title><item><enclosure url='/episode'/></item></channel></rss>",
            "x".repeat(20 * 1024)
        );
        let server = crate::test_support::Server::new(move |request, stream| {
            if request.starts_with("HEAD ") {
                crate::test_support::response(stream, 405, "text/plain", b"");
            } else {
                crate::test_support::response(
                    stream,
                    200,
                    "application/octet-stream",
                    xml.as_bytes(),
                );
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let stop = AtomicBool::new(false);
        for (path, is_feed) in [
            ("stream", false),
            ("stream.rss", true),
            ("stream.atom", true),
        ] {
            let url = format!("{}/{path}", server.url);
            assert_eq!(
                resolve(&config, &url, &stop).unwrap().is_some(),
                is_feed,
                "{path}"
            );
        }
    }

    #[test]
    fn binary_audio_at_a_feed_path_goes_to_the_player() {
        let wav = crate::test_support::fixture("pcm_s16le", "wav");
        let server = crate::test_support::Server::new(move |request, stream| {
            if request.starts_with("HEAD ") {
                crate::test_support::response(stream, 405, "text/plain", b"");
            } else {
                crate::test_support::response(stream, 200, "application/octet-stream", &wav);
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        for ext in ["rss", "atom", "xml"] {
            assert!(
                resolve(
                    &config,
                    &format!("{}/audio.{ext}", server.url),
                    &AtomicBool::new(false)
                )
                .unwrap()
                .is_none()
            );
        }
    }

    #[test]
    fn recognized_feed_reads_a_slow_xml_root_with_the_request_timeout() {
        let server = crate::test_support::Server::new(|request, stream| {
            if request.starts_with("HEAD /feed.rss ") {
                crate::test_support::response(stream, 405, "text/plain", b"");
            } else if request.starts_with("HEAD /from-head ") {
                crate::test_support::response(stream, 200, "application/rss+xml", b"");
            } else if request.starts_with("HEAD ") {
                crate::test_support::response(stream, 405, "text/plain", b"");
            } else {
                let (prefix, suffix) = if request.starts_with("GET /feed.xml ") {
                    (
                        b"<rss>".as_slice(),
                        b"<channel><title>Show</title><item><enclosure url='/audio'/></item></channel></rss>".as_slice(),
                    )
                } else {
                    (
                        b"<rs".as_slice(),
                        b"s><channel><title>Show</title><item><enclosure url='/audio'/></item></channel></rss>".as_slice(),
                    )
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
                stream.write_all(prefix).unwrap();
                std::thread::sleep(Duration::from_millis(2600));
                let _ = stream.write_all(suffix);
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.request_timeout_secs = 12;
        for path in ["feed.rss", "from-head", "feed.xml"] {
            let playlist = resolve(
                &config,
                &format!("{}/{path}", server.url),
                &AtomicBool::new(false),
            )
            .unwrap()
            .expect(path);
            assert_eq!(playlist.tracks[0].url, format!("{}/audio", server.url));
        }
    }

    #[test]
    fn slow_unclassified_body_releases_probe_before_the_feed_timeout() {
        let server = crate::test_support::Server::new(|request, stream| {
            if request.starts_with("HEAD ") {
                crate::test_support::response(stream, 405, "text/plain", b"");
                return;
            }
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n").unwrap();
            // Hold the body open until the resolver drops the GET connection.
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let _ = stream.read(&mut [0; 1]);
        });
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.request_timeout_secs = 6;
        for path in ["stream", "stream.xml"] {
            let started = Instant::now();
            assert!(
                resolve(
                    &config,
                    &format!("{}/{path}", server.url),
                    &AtomicBool::new(false),
                )
                .unwrap()
                .is_none()
            );
            assert!(started.elapsed() < Duration::from_secs(5), "{path}");
        }
    }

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
