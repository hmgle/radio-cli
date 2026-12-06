use crate::error::{DomainError, ErrorCode};
use crate::{USER_AGENT, config::Config, model::Station, store::Store};
use anyhow::{Context, Result, bail};
use hickory_resolver::Resolver;
use rand::seq::SliceRandom;
use reqwest::blocking::Client;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub struct Directory {
    client: Client,
    servers: Vec<String>,
    explicit: Option<String>,
    stop: Arc<AtomicBool>,
}

impl Directory {
    pub fn new(config: &Config, stop: Arc<AtomicBool>) -> Result<Self> {
        let client = Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(config.settings.connect_timeout_secs))
            .timeout(Duration::from_secs(config.settings.request_timeout_secs))
            .build()?;
        Ok(Self {
            client,
            servers: vec![],
            explicit: config.settings.api_url.clone(),
            stop,
        })
    }

    fn discover(&mut self) -> Result<()> {
        if !self.servers.is_empty() {
            return Ok(());
        }
        if let Some(url) = &self.explicit {
            self.servers.push(url.trim_end_matches('/').to_owned());
            return Ok(());
        }
        let discovered = (|| -> Result<_> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(async {
                let resolver = Resolver::builder_tokio()?.build()?;
                Ok(tokio::time::timeout(
                    Duration::from_secs(3),
                    resolver.srv_lookup("_api._tcp.radio-browser.info."),
                )
                .await??)
            })
        })();
        if let Ok(records) = discovered {
            for answer in records.answers() {
                let hickory_resolver::proto::rr::RData::SRV(record) = &answer.data else {
                    continue;
                };
                let name = record.target.to_utf8().trim_end_matches('.').to_owned();
                if valid_directory_host(&name) {
                    self.servers.push(format!("https://{name}"));
                }
            }
        }
        if self.servers.is_empty() {
            #[derive(serde::Deserialize)]
            struct Server {
                name: String,
            }
            let rows: Vec<Server> = self
                .client
                .get("https://all.api.radio-browser.info/json/servers")
                .send()?
                .error_for_status()?
                .json()?;
            for row in rows {
                if valid_directory_host(&row.name) {
                    self.servers.push(format!("https://{}", row.name));
                }
            }
        }
        self.servers.shuffle(&mut rand::rng());
        if self.servers.is_empty() {
            bail!(DomainError::new(ErrorCode::NoDirectoryServers));
        }
        Ok(())
    }

    fn get(&mut self, path: &str, params: &[(&str, String)]) -> Result<Vec<Station>> {
        self.discover()?;
        let mut last = None;
        for server in self.servers.iter().take(3) {
            if self.stop.load(Ordering::Relaxed) {
                bail!(DomainError::new(ErrorCode::Cancelled));
            }
            let result = self.fetch(server, path, params);
            match result {
                Ok(rows) => return Ok(rows),
                Err(e) => last = Some(e),
            }
        }
        Err(last.context(DomainError::new(ErrorCode::DirectoryRequest))?)
    }

    fn fetch(&self, server: &str, path: &str, params: &[(&str, String)]) -> Result<Vec<Station>> {
        if self.stop.load(Ordering::Relaxed) {
            bail!(DomainError::new(ErrorCode::Cancelled));
        }
        let response = self
            .client
            .get(format!("{server}{path}"))
            .query(params)
            .send()?
            .error_for_status()?;
        use std::io::Read;
        let mut bytes = Vec::new();
        response
            .take(16 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 16 * 1024 * 1024 {
            bail!(DomainError::new(ErrorCode::DirectoryResponseTooLarge));
        }
        let mut rows: Vec<Station> = serde_json::from_slice(&bytes)?;
        for row in &mut rows {
            row.active = true;
            row.custom = false;
        }
        Ok(rows)
    }

    pub fn bootstrap(&mut self, store: &mut Store) -> Result<usize> {
        let rows = self.get(
            "/json/stations/search",
            &[
                ("limit", "1000".into()),
                ("hidebroken", "true".into()),
                ("order", "clickcount".into()),
                ("reverse", "true".into()),
            ],
        )?;
        let rows: Vec<_> = rows.into_iter().filter(valid_identity).collect();
        store.bootstrap(&rows, || self.stop.load(Ordering::Relaxed))
    }

    pub fn sync(&mut self, store: &mut Store, progress: impl FnMut(usize)) -> Result<usize> {
        self.sync_with_policy(store, progress, false)
    }

    pub fn sync_with_policy(
        &mut self,
        store: &mut Store,
        mut progress: impl FnMut(usize),
        accept_shrink: bool,
    ) -> Result<usize> {
        self.discover()?;
        let mut failures = Vec::new();
        let mut attempts = Vec::new();
        let sync_id = uuid::Uuid::new_v4();
        // A failed page discards the entire staging snapshot before failover.
        for server in self.servers.iter().take(3) {
            store.begin_sync()?;
            progress(0);
            let mut offset = 0usize;
            let mut invalid = 0usize;
            let mut valid = 0usize;
            let result = (|| -> Result<()> {
                loop {
                    let rows = self.fetch(
                        server,
                        "/json/stations/search",
                        &[
                            ("limit", "1000".into()),
                            ("offset", offset.to_string()),
                            ("hidebroken", "true".into()),
                            ("order", "name".into()),
                        ],
                    )?;
                    let received = rows.len();
                    validate_page(offset, received)?;
                    if self.stop.load(Ordering::Relaxed) {
                        bail!(DomainError::new(ErrorCode::Cancelled));
                    }
                    let rows: Vec<_> = rows.into_iter().filter(valid_identity).collect();
                    valid += rows.len();
                    invalid += received - rows.len();
                    store.stage(&rows)?;
                    offset += received;
                    progress(offset);
                    if received < 1000 {
                        break;
                    }
                }
                if store.incoming_count()? == 0 {
                    bail!(DomainError::new(ErrorCode::EmptyCatalog));
                }
                Ok(())
            })();
            if self.stop.load(Ordering::Relaxed) {
                bail!(DomainError::new(ErrorCode::Cancelled));
            }
            let error = result.as_ref().err().map(|error| format!("{error:#}"));
            let mut report_before_publication = None;
            let mut record_attempt = |store: &Store, count: usize| -> Result<Option<DomainError>> {
                let previous = store.directory_count()?;
                let suspicious =
                    error.is_none() && count.saturating_mul(4) < previous.saturating_mul(3);
                attempts.push(serde_json::json!({
                    "server":server, "raw":offset, "valid":valid, "invalid":invalid,
                    "duplicates":valid.saturating_sub(count), "unique":count, "previous":previous,
                    "shrink_requires_acceptance":suspicious, "accepted":accept_shrink, "error":error,
                }));
                if error.is_none() && (!suspicious || accept_shrink) {
                    report_before_publication = Some(store.meta("last_sync_attempt")?);
                }
                store.set_meta("last_sync_attempt", &sync_report(sync_id, &attempts))?;
                if suspicious && !accept_shrink {
                    failures.push(format!("{server}: {previous} → {count} (>25%)"));
                    return Ok(Some(
                        DomainError::new(ErrorCode::CatalogShrink)
                            .with("servers", failures.join("; ")),
                    ));
                }
                Ok(None)
            };
            match result {
                Ok(()) => {
                    let published = store.finish_sync_cancellable(
                        || self.stop.load(Ordering::Relaxed),
                        record_attempt,
                    );
                    if let Err(error) = &published
                        && let Some(previous) = report_before_publication
                    {
                        attempts
                            .last_mut()
                            .expect("publication recorded an attempt")["error"] =
                            serde_json::json!(format!("{error:#}"));
                        let report = sync_report(sync_id, &attempts);
                        store
                            .record_rolled_back_sync(previous.as_deref(), &report)
                            .with_context(|| {
                                format!(
                                    "saving diagnostics for catalog publication error: {error:#}"
                                )
                            })?;
                    }
                    return published;
                }
                Err(error) => {
                    record_attempt(store, store.incoming_count()?)?;
                    failures.push(format!("{server}: {error:#}"));
                }
            }
        }
        bail!(DomainError::new(ErrorCode::DirectorySync).with("servers", failures.join("; ")))
    }

    pub fn refresh(&mut self, uuid: &str) -> Result<Option<Station>> {
        uuid::Uuid::parse_str(uuid)?;
        Ok(self
            .get(&format!("/json/stations/byuuid/{uuid}"), &[])?
            .into_iter()
            .find(|row| row.stationuuid == uuid && valid_identity(row)))
    }

    pub fn click(&mut self, uuid: &str) -> Result<()> {
        uuid::Uuid::parse_str(uuid)?;
        self.discover()?;
        self.client
            .post(format!("{}/json/url/{uuid}", self.servers[0]))
            .timeout(Duration::from_secs(3))
            .send()?
            .error_for_status()?;
        Ok(())
    }
}

fn sync_report(sync_id: uuid::Uuid, attempts: &[serde_json::Value]) -> String {
    let mut report = attempts
        .last()
        .expect("a sync report requires an attempt")
        .clone();
    report["sync_id"] = serde_json::json!(sync_id);
    report["attempts"] = serde_json::json!(attempts);
    report.to_string()
}

pub(crate) fn valid_directory_host(name: &str) -> bool {
    let suffix = ".api.radio-browser.info";
    if name.len() <= suffix.len()
        || !name.ends_with(suffix)
        || name.starts_with('.')
        || name.bytes().any(|b| b.is_ascii_control())
    {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(&format!("https://{name}")) else {
        return false;
    };
    url.host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case(name) && host.ends_with(suffix))
        && url.port().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

fn validate_page(offset: usize, received: usize) -> Result<()> {
    if received > 1000 {
        bail!(DomainError::new(ErrorCode::InvalidPagination));
    }
    if offset.saturating_add(received) > 200_000 {
        bail!(DomainError::new(ErrorCode::CatalogTooLarge));
    }
    Ok(())
}

fn valid_identity(station: &Station) -> bool {
    !crate::clean_text(&station.name).trim().is_empty()
        && uuid::Uuid::parse_str(&station.stationuuid).is_ok()
}

#[cfg(test)]
pub(crate) fn validate_page_for_test(offset: usize, received: usize) -> Result<()> {
    validate_page(offset, received)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    fn server(responses: Vec<(u16, Vec<u8>)>) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let mut requests = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut bytes = [0; 8192];
                let n = stream.read(&mut bytes).unwrap();
                requests.push(String::from_utf8_lossy(&bytes[..n]).into());
                write!(stream, "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                stream.write_all(&body).unwrap();
            }
            requests
        });
        (url, handle)
    }

    #[test]
    fn a_full_catalog_at_the_limit_can_end_with_an_empty_page() {
        assert!(validate_page(199_000, 1000).is_ok());
        assert!(validate_page(200_000, 0).is_ok());
        let error = validate_page(200_000, 1).unwrap_err();
        assert_eq!(
            error.downcast_ref::<DomainError>().unwrap().code,
            ErrorCode::CatalogTooLarge
        );
    }

    #[test]
    fn failover_restarts_the_whole_snapshot() {
        let first = Station {
            stationuuid: uuid::Uuid::new_v4().to_string(),
            name: "Only A".into(),
            ..Station::default()
        };
        let second = Station {
            stationuuid: uuid::Uuid::new_v4().to_string(),
            name: "Only B".into(),
            ..Station::default()
        };
        let (a, a_handle) = server(vec![
            (200, serde_json::to_vec(&vec![first.clone(); 1000]).unwrap()),
            (500, b"{}".to_vec()),
        ]);
        let (b, b_handle) = server(vec![(
            200,
            serde_json::to_vec(&vec![second.clone()]).unwrap(),
        )]);
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config_with_api(dir.path(), &a);
        let mut store = Store::open(&dir.path().join("radio.db")).unwrap();
        let mut directory = Directory::new(&config, Arc::new(AtomicBool::new(false))).unwrap();
        directory.servers = vec![a, b];
        assert_eq!(directory.sync(&mut store, |_| {}).unwrap(), 1);
        assert!(store.station(&first.stationuuid).is_err());
        assert!(store.station(&second.stationuuid).unwrap().active);
        assert!(a_handle.join().unwrap()[1].contains("offset=1000"));
        assert!(b_handle.join().unwrap()[0].contains("offset=0"));
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    use crate::test_support::{self, Server, response};
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn shrink_rejection_does_not_fetch_another_full_replica() {
        let row = Station {
            stationuuid: uuid::Uuid::new_v4().to_string(),
            name: "smaller".into(),
            ..Station::default()
        };
        let body = serde_json::to_vec(&vec![row]).unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let first = Server::new(move |_, stream| {
            count.fetch_add(1, Ordering::Relaxed);
            response(stream, 200, "application/json", &body);
        });
        let backup_requests = Arc::new(AtomicUsize::new(0));
        let count = backup_requests.clone();
        let second = Server::new(move |_, stream| {
            count.fetch_add(1, Ordering::Relaxed);
            response(stream, 200, "application/json", b"[]");
        });
        let dir = tempfile::tempdir().unwrap();
        let config = test_support::config(dir.path());
        let mut store = Store::open(&dir.path().join("radio.db")).unwrap();
        for i in 0..8 {
            store
                .upsert(&Station {
                    stationuuid: uuid::Uuid::new_v4().to_string(),
                    name: format!("old {i}"),
                    active: true,
                    ..Station::default()
                })
                .unwrap();
        }
        let mut directory = Directory::new(&config, Arc::new(AtomicBool::new(false))).unwrap();
        directory.servers = vec![first.url.clone(), second.url.clone()];
        let error = directory.sync(&mut store, |_| {}).unwrap_err().to_string();
        assert!(error.contains("accept-shrink"));
        assert!(error.contains(&first.url));
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        assert_eq!(backup_requests.load(Ordering::Relaxed), 0);
        assert_eq!(store.count().unwrap(), 8);
        assert_eq!(
            directory
                .sync_with_policy(&mut store, |_| {}, true)
                .unwrap(),
            1
        );
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        assert_eq!(backup_requests.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn exhausted_failover_reports_every_attempted_server() {
        let first = Server::new(|_, stream| response(stream, 500, "application/json", b"{}"));
        let second = Server::new(|_, stream| response(stream, 503, "application/json", b"{}"));
        let dir = tempfile::tempdir().unwrap();
        let config = test_support::config(dir.path());
        let mut store = Store::open(&dir.path().join("radio.db")).unwrap();
        let mut directory = Directory::new(&config, Arc::new(AtomicBool::new(false))).unwrap();
        directory.servers = vec![first.url.clone(), second.url.clone()];
        let error = directory.sync(&mut store, |_| {}).unwrap_err().to_string();
        assert!(error.contains(&first.url));
        assert!(error.contains(&second.url));
        assert!(error.contains("500"));
        assert!(error.contains("503"));
        let report: serde_json::Value =
            serde_json::from_str(&store.meta("last_sync_attempt").unwrap().unwrap()).unwrap();
        assert_eq!(report["attempts"].as_array().unwrap().len(), 2);
        assert_eq!(report["attempts"][0]["server"], first.url);
        assert_eq!(report["attempts"][1]["server"], second.url);
    }
}
