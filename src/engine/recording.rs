use super::*;

#[derive(Default)]
pub(super) struct RecordingController {
    pub(super) recording_probe: Option<RecordingProbe>,
    pub(super) retiring_probes: Vec<Background<serde_json::Value>>,
    pub(super) finalizing: Option<Background<crate::model::Recording>>,
    pub(super) recorder: Option<Recorder>,
}

pub(super) struct RecordingProbe {
    generation: u64,
    station: Station,
    track: String,
    url: String,
    dir: std::path::PathBuf,
    duration: Option<Duration>,
    task: Option<Background<serde_json::Value>>,
    pub(super) artwork_deadline: Instant,
}

impl RecordingController {
    pub(super) fn busy(&self) -> bool {
        self.recording_probe.is_some()
            || self.recorder.is_some()
            || self.finalizing.is_some()
            || !self.retiring_probes.is_empty()
    }

    fn require_idle(&self) -> Result<()> {
        if self.busy() {
            bail!(DomainError::new(ErrorCode::RecordingBusy));
        }
        Ok(())
    }

    pub(super) fn clear_finished(&self, session: &mut Session) {
        if matches!(
            session.status.recording_state,
            RecordingState::Done | RecordingState::Failed { .. }
        ) {
            session.status.recording_state = RecordingState::Idle;
            session.status.recording_path.clear();
            session.status.recording_ms = 0;
        }
    }

    pub(super) fn toggle_recording(
        &mut self,
        session: &mut Session,
        target: status::PlaybackTarget<'_>,
    ) -> Result<()> {
        if self.recorder.is_some() || self.recording_probe.is_some() {
            return self.stop_recording(session, None);
        }
        self.record_current(session, target, None, None)
    }

    pub(super) fn record_current(
        &mut self,
        session: &mut Session,
        target: status::PlaybackTarget<'_>,
        duration: Option<Duration>,
        dir: Option<&std::path::Path>,
    ) -> Result<()> {
        self.require_idle()?;
        if matches!(
            target.source_kind,
            status::SourceKind::Local | status::SourceKind::Episode
        ) {
            bail!(DomainError::new(ErrorCode::LocalRecording));
        }
        if matches!(
            target.source_kind,
            status::SourceKind::Ephemeral | status::SourceKind::DirectPodcast
        ) {
            bail!(DomainError::new(ErrorCode::EphemeralRecording));
        }
        if !session.status.playing() {
            bail!(DomainError::new(ErrorCode::WaitForPlayback));
        }
        let station = session
            .status
            .station
            .clone()
            .context(DomainError::new(ErrorCode::NotPlaying))?;
        let track = session.status.title.clone();
        if session.background_media {
            let config = session.config.clone();
            let url = target.url.to_owned();
            let input = url.clone();
            session.artwork.cancel();
            let task = if session.artwork.quiescent() {
                Some(Background::start("radio-record-probe", move |cancel| {
                    recorder::probe(&config, &input, &cancel)
                })?)
            } else {
                None
            };
            self.recording_probe = Some(RecordingProbe {
                generation: target.generation,
                station,
                track,
                url,
                dir: dir.unwrap_or(&session.config.recording_dir).into(),
                duration,
                task,
                artwork_deadline: super::artwork::handoff_deadline(&session.config),
            });
            session.status.recording_state = RecordingState::Probing;
            session.status.recording_ms = 0;
            session.status.recording_path.clear();
            session.status.message = crate::t!("recording_probing").into();
            Ok(())
        } else {
            self.start_recording(
                session,
                recorder::RecordingMetadata {
                    station: &station,
                    track: Some(&track),
                    id: None,
                    requested_until: None,
                },
                target.url.to_owned(),
                duration,
                dir,
            )
        }
    }

    pub(super) fn standalone_record(
        &mut self,
        session: &mut Session,
        uuid: &str,
        duration: Option<Duration>,
        dir: Option<&std::path::Path>,
    ) -> Result<()> {
        self.require_idle()?;
        let mut station = session.store.station(uuid)?;
        let mut tried = Vec::new();
        let mut last = None;
        for refresh in [false, true] {
            if refresh {
                if station.custom {
                    break;
                }
                if let Ok(Some(updated)) = session.directory.refresh(uuid) {
                    session.store.upsert(&updated)?;
                    station = updated;
                }
            }
            for url in station.stream_candidates(&session.store.backups(uuid)?) {
                if tried.contains(&url) {
                    continue;
                }
                tried.push(url.clone());
                match recorder::probe(&session.config, &url, &session.stop).and_then(|info| {
                    let codec = info["streams"][0]["codec_name"]
                        .as_str()
                        .context(DomainError::new(ErrorCode::NoAudio))?;
                    recorder::format_for_codec(codec)?;
                    Ok(info)
                }) {
                    Ok(info) => {
                        let recorder = Recorder::start_with_info(
                            &session.config,
                            &session.store,
                            &station,
                            &url,
                            dir.unwrap_or(&session.config.recording_dir),
                            duration,
                            info,
                        )?;
                        self.attach_recorder(session, recorder);
                        return Ok(());
                    }
                    Err(error) => {
                        if session.stop.load(std::sync::atomic::Ordering::Relaxed)
                            || error.chain().any(|cause| {
                                cause.downcast_ref::<std::io::Error>().is_some_and(|e| {
                                    matches!(
                                        e.kind(),
                                        std::io::ErrorKind::NotFound
                                            | std::io::ErrorKind::PermissionDenied
                                    )
                                })
                            })
                        {
                            return Err(error);
                        }
                        last = Some(error);
                    }
                }
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!(DomainError::new(ErrorCode::NoRecordingStream))))
            .context(DomainError::new(ErrorCode::RecordingSourcesFailed))
    }

    fn start_recording(
        &mut self,
        session: &mut Session,
        metadata: recorder::RecordingMetadata<'_>,
        url: String,
        duration: Option<Duration>,
        dir: Option<&std::path::Path>,
    ) -> Result<()> {
        let dir = dir.unwrap_or(&session.config.recording_dir);
        let info = recorder::probe(&session.config, &url, &session.stop)?;
        let recorder = Recorder::start_with_metadata(
            &session.config,
            &session.store,
            metadata,
            &url,
            dir,
            duration,
            info,
        )?;
        self.attach_recorder(session, recorder);
        Ok(())
    }

    fn attach_recorder(&mut self, session: &mut Session, recorder: Recorder) {
        session.status.recording_path = recorder.record.path.clone();
        let estimated = recorder.space_estimated;
        self.recorder = Some(recorder);
        session.status.recording_state = RecordingState::Recording;
        session.status.recording_ms = 0;
        session.status.message = if estimated {
            crate::t!("recording_started")
        } else {
            crate::t!("recording_space_unestimated")
        }
        .into();
    }

    fn recording_finished(&mut self, session: &mut Session, record: crate::model::Recording) {
        session.status.recording_state = if record.status == "complete" {
            RecordingState::Done
        } else {
            RecordingState::Failed {
                reason: record
                    .error
                    .clone()
                    .unwrap_or_else(|| record.status.clone()),
            }
        };
        session.status.message = recorder::format_recording_summary(&record);
        session.status.recording_path = record.path;
    }

    pub(super) fn stop_recording(
        &mut self,
        session: &mut Session,
        reason: Option<&str>,
    ) -> Result<()> {
        if let Some(probe) = self.recording_probe.take() {
            if let Some(task) = probe.task {
                task.cancel();
                self.retiring_probes.push(task);
            }
            session.status.message = crate::t!("recording_probe_cancelled").into();
            session.status.recording_state = RecordingState::Idle;
        }
        if let Some(recorder) = self.recorder.take() {
            session.status.recording_state = RecordingState::Finalizing;
            if session.background_media {
                let config = session.config.clone();
                let reason = reason.map(str::to_owned);
                let lock = session._lock.clone();
                self.finalizing = Some(Background::start("radio-finalize", move |cancel| {
                    let _lock = lock;
                    let store = Store::open(&config.data_dir.join("radio.db"))?;
                    recorder.finish_cancellable(&config, &store, reason.as_deref(), &cancel)
                })?);
                session.status.message = crate::t!("recording_finalizing_background").into();
            } else {
                let record = recorder.finish(&session.config, &session.store, reason)?;
                self.recording_finished(session, record);
            }
        }
        Ok(())
    }

    pub(super) fn record_poll_background(
        &mut self,
        session: &mut Session,
        playback_generation: u64,
    ) -> Result<()> {
        self.retiring_probes.retain(|task| task.poll().is_none());
        if let Some(probe) = &self.recording_probe
            && probe.task.is_none()
            && !session.artwork.quiescent()
            && let Err(error) = super::artwork::handoff_expired(probe.artwork_deadline)
        {
            self.recording_probe = None;
            let reason = format!("{error:#}");
            session.status.recording_state = RecordingState::Failed {
                reason: reason.clone(),
            };
            session.status.message = reason;
        }
        if let Some(probe) = self.recording_probe.as_mut()
            && probe.task.is_none()
            && session.artwork.quiescent()
        {
            let config = session.config.clone();
            let input = probe.url.clone();
            probe.task = Some(Background::start("radio-record-probe", move |cancel| {
                recorder::probe(&config, &input, &cancel)
            })?);
        }
        if let Some(result) = self
            .recording_probe
            .as_ref()
            .and_then(|probe| probe.task.as_ref().and_then(Background::poll))
        {
            let probe = self.recording_probe.take().unwrap();
            session.status.recording_state = RecordingState::Idle;
            if probe.generation == playback_generation {
                match result.and_then(|info| {
                    Recorder::start_with_metadata(
                        &session.config,
                        &session.store,
                        recorder::RecordingMetadata {
                            station: &probe.station,
                            track: Some(&probe.track),
                            id: None,
                            requested_until: None,
                        },
                        &probe.url,
                        &probe.dir,
                        probe.duration,
                        info,
                    )
                }) {
                    Ok(recorder) => self.attach_recorder(session, recorder),
                    Err(error) => {
                        session.status.recording_state = RecordingState::Failed {
                            reason: format!("{error:#}"),
                        };
                        session.status.message =
                            crate::t!("recording_start_failed", "error" => format!("{error:#}"));
                    }
                }
            }
        }
        if let Some(result) = self.finalizing.as_ref().and_then(Background::poll) {
            self.finalizing = None;
            match result {
                Ok(record) => self.recording_finished(session, record),
                Err(error) => {
                    session.status.recording_state = RecordingState::Failed {
                        reason: format!("{error:#}"),
                    };
                    session.status.message =
                        crate::t!("recording_finalize_failed", "error" => format!("{error:#}"))
                }
            }
        }
        Ok(())
    }

    pub(super) fn recording_tick(&mut self, session: &mut Session) -> Result<()> {
        if let Some(recorder) = self.recorder.as_mut() {
            let ended = recorder.poll()?;
            session.status.recording_ms = recorder.elapsed_ms();
            if ended {
                self.stop_recording(session, None)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_stops_tui_recording_on_low_disk_space_and_surfaces_reason() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = crate::test_support::fake_mpv(dir.path())
            .to_string_lossy()
            .into();
        let chunk = crate::test_support::fixture("libmp3lame", "mp3");
        let server = crate::test_support::Server::new(move |_, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n\r\n",
            );
            for _ in 0..30 {
                if stream.write_all(&chunk).is_err() {
                    break;
                }
                let _ = stream.flush();
                std::thread::sleep(Duration::from_millis(150));
            }
        });
        let custom_dir = dir.path().join("tui-custom-rec");
        let stop = Arc::new(AtomicBool::new(false));
        let mut engine = Engine::new(config, stop).unwrap();
        engine.enable_background_media().unwrap();
        let station = Station {
            stationuuid: uuid::Uuid::new_v4().to_string(),
            name: "TUI Space FM".into(),
            url: server.url.clone(),
            bitrate: 128,
            custom: true,
            active: true,
            ..Default::default()
        };
        engine.store().upsert(&station).unwrap();
        engine.play(&station.stationuuid).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !engine.status().playing() {
            assert!(Instant::now() < deadline);
            engine.tick().unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }

        engine.record_current(None, Some(&custom_dir)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while engine.recording.recorder.is_none() {
            assert!(Instant::now() < deadline);
            engine.tick().unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        let threshold = 20 * 1024 * 1024;
        engine
            .recording
            .recorder
            .as_mut()
            .unwrap()
            .set_space_monitor_for_test(Duration::from_millis(15), threshold, move |_| {
                Ok(10 * 1024 * 1024)
            });

        let deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(
            engine.status().recording_state,
            RecordingState::Failed { .. }
        ) {
            assert!(
                Instant::now() < deadline,
                "expected low-space stop, got {:?}",
                engine.status().recording_state
            );
            engine.tick().unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        let saved = engine.store().recordings(1).unwrap().remove(0);
        assert_eq!(saved.status, "interrupted");
        assert!(saved.path.ends_with(".part"));
        assert!(std::path::Path::new(&saved.path).exists());
        assert_eq!(
            engine.status().message,
            recorder::format_recording_summary(&saved)
        );
        let RecordingState::Failed { reason } = &engine.status().recording_state else {
            panic!("expected failed recording state with low-space reason");
        };
        assert_eq!(Some(reason.as_str()), saved.error.as_deref());
        assert!(reason.contains(&threshold.to_string()));
        engine.shutdown().unwrap();
    }
}
