use crate::{
    config::validate_url,
    error::{DomainError, ErrorCode},
    model::Station,
    store::Store,
};
use anyhow::{Result, bail};

mod diagnostics;
pub(crate) use diagnostics::doctor_report;

#[derive(Clone, clap::Subcommand)]
pub enum StationCommand {
    Add {
        name: String,
        url: String,
        #[arg(long = "backup-url")]
        backups: Vec<String>,
    },
    Edit {
        uuid: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        url: Option<String>,
        #[arg(long = "backup-url")]
        backups: Vec<String>,
    },
    Remove {
        uuid: String,
        #[arg(long)]
        keep_references: bool,
    },
    Backups {
        uuid: String,
        #[arg(long)]
        add: Vec<String>,
        #[arg(long)]
        remove: Vec<String>,
    },
}

pub enum StationChange {
    Added(Station),
    Updated(Station),
    Removed {
        uuid: String,
        placeholder_kept: bool,
    },
    Backups {
        uuid: String,
        urls: Vec<String>,
    },
}

pub fn change_station(store: &mut Store, command: StationCommand) -> Result<StationChange> {
    Ok(match command {
        StationCommand::Add { name, url, backups } => {
            StationChange::Added(add_station(store, name, url, &backups)?)
        }
        StationCommand::Edit {
            uuid,
            name,
            url,
            backups,
        } => StationChange::Updated(edit_station(store, &uuid, name, url, &backups)?),
        StationCommand::Remove {
            uuid,
            keep_references,
        } => {
            let placeholder_kept = store.remove_custom(&uuid, keep_references)?;
            StationChange::Removed {
                uuid,
                placeholder_kept,
            }
        }
        StationCommand::Backups { uuid, add, remove } => StationChange::Backups {
            urls: store.update_backups(&uuid, &add, &remove)?,
            uuid,
        },
    })
}

pub use crate::config::normalized_url;

pub fn add_station(
    store: &mut Store,
    name: String,
    url: String,
    backups: &[String],
) -> Result<Station> {
    validate(&name, &url, backups)?;
    let station = Station {
        stationuuid: uuid::Uuid::new_v4().to_string(),
        name: name.trim().into(),
        url: url.clone(),
        url_resolved: url,
        active: true,
        custom: true,
        lastcheckok: 1,
        ..Station::default()
    };
    store.save_custom(&station, Some(backups))?;
    Ok(station)
}

pub fn edit_station(
    store: &mut Store,
    uuid: &str,
    name: Option<String>,
    url: Option<String>,
    backups: &[String],
) -> Result<Station> {
    store.edit_custom(uuid, (!backups.is_empty()).then_some(backups), |station| {
        if let Some(name) = name {
            station.name = name.trim().into();
        }
        if let Some(url) = url {
            station.url = url.clone();
            station.url_resolved = url;
        }
        validate(&station.name, station.primary_url(), backups)
    })
}

fn validate(name: &str, url: &str, backups: &[String]) -> Result<()> {
    if name.trim().is_empty() {
        bail!(DomainError::new(ErrorCode::EmptyStationName));
    }
    validate_url(url)?;
    for backup in backups {
        validate_url(backup)?;
    }
    Ok(())
}

pub fn open_recordings(
    dir: &std::path::Path,
    stop: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut command = std::process::Command::new(opener);
    command.arg(dir);
    crate::process::open_directory(command, std::time::Duration::from_secs(5), stop)
}

/// Delete files first and the index last. Missing files make retries idempotent;
/// other filesystem errors retain the index for diagnosis and another attempt.
pub fn delete_recording(store: &Store, id: &str, index_only: bool) -> Result<()> {
    delete_recording_in(store, None, id, index_only)
}

pub fn delete_recording_with_config(
    config: &crate::config::Config,
    store: &Store,
    id: &str,
    index_only: bool,
) -> Result<()> {
    delete_recording_in(store, Some(config), id, index_only)
}

fn delete_recording_in(
    store: &Store,
    config: Option<&crate::config::Config>,
    id: &str,
    index_only: bool,
) -> Result<()> {
    let _lock = match config {
        Some(cfg) => Some(crate::recorder::RecordingLock::acquire(
            &cfg.runtime_dir,
            id,
        )?),
        None => None,
    };
    let record = store.recording(id)?;
    if matches!(record.status.as_str(), "recording" | "finalizing") || record.recovery_pending {
        bail!(DomainError::new(ErrorCode::RecordingInUse));
    }
    // Invalidate any cached recording translations BEFORE deleting media/index
    // so a locked or unwritable translation cache fails atomically without
    // leaving orphaned files or stale translation rows behind.
    if let Some(cfg) = config {
        crate::translate::cache::invalidate_item(cfg, "recording", id)?;
    }
    if !index_only {
        for path in [
            std::path::PathBuf::from(&record.path),
            std::path::PathBuf::from(format!("{}.json", record.path)),
        ] {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(
                        anyhow::Error::new(error).context(format!("{} ({id})", path.display()))
                    );
                }
            }
        }
    }
    if let Some(cfg) = config {
        crate::transcript::remove_recording_cache_files(cfg, id);
    }
    store.remove_recording_index(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};

    #[test]
    fn editing_cannot_recreate_a_station_removed_before_the_write_lock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("radio.db");
        let mut store = Store::open(&path)?;
        let station = add_station(&mut store, "old".into(), "https://example.test".into(), &[])?;
        let id = station.stationuuid.clone();
        // Commit the removal at the last point before the editor acquires its lock.
        store
            .conn
            .authorizer(Some(move |context: AuthContext<'_>| {
                if matches!(
                    context.action,
                    AuthAction::Transaction {
                        operation: TransactionOperation::Begin
                    }
                ) {
                    Store::open(&path)
                        .unwrap()
                        .remove_custom(&id, false)
                        .unwrap();
                }
                Authorization::Allow
            }))?;
        assert!(
            edit_station(
                &mut store,
                &station.stationuuid,
                Some("new".into()),
                None,
                &[]
            )
            .is_err()
        );
        assert!(store.station(&station.stationuuid).is_err());
        Ok(())
    }
}
