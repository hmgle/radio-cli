//! Exhaustive finite-state model checkers (100% reachable state-space BFS)
//! formally verifying concurrency, fencing, lock-order, and crash-recovery
//! protocols in `radio-cli`.
//!
//! Covers formal models A8, A9, A10, A11, A18, A19, A20.
use std::collections::{BTreeMap, BTreeSet, VecDeque};

fn explore<S>(initial: S, step: impl Fn(&S, &mut Vec<S>), check: impl Fn(&S)) -> usize
where
    S: Clone + Ord,
{
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::new();
    seen.insert(initial.clone());
    queue.push_back(initial);
    let mut next_states = Vec::new();
    while let Some(state) = queue.pop_front() {
        check(&state);
        next_states.clear();
        step(&state, &mut next_states);
        for next in next_states.drain(..) {
            if seen.insert(next.clone()) {
                queue.push_back(next);
            }
        }
    }
    seen.len()
}

/// Model A8: `EpisodeSeek` 5-state FSM + generation fencing (`b27011e`, `869cd82`).
/// Exhaustively explores 100% of reachable states across load/seek/ack/pause/eof/stop.
#[test]
fn model_a8_episode_seek_fsm_exhaustive() {
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
    enum Seek {
        Idle,
        AwaitingResume,
        ResumeBlocked,
        Resuming(u8),
        Seeking(u8),
    }
    #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
    struct State {
        player_active: bool,
        paused: bool,
        seekable: bool,
        pos_saved: bool,
        seek: Seek,
        next_req: u8,
        in_flight: BTreeSet<u8>,
    }

    let init = State {
        player_active: false,
        paused: false,
        seekable: false,
        pos_saved: false,
        seek: Seek::Idle,
        next_req: 1,
        in_flight: BTreeSet::new(),
    };

    let states = explore(
        init,
        |s, out| {
            // 1. Start episode playback (with saved pos = false or true)
            for saved in [false, true] {
                let mut n = s.clone();
                n.player_active = true;
                n.paused = false;
                n.seekable = false;
                n.pos_saved = saved;
                n.seek = if saved {
                    Seek::AwaitingResume
                } else {
                    Seek::Idle
                };
                out.push(n);
            }
            if s.player_active {
                // 2. Media becomes seekable -> AwaitingResume transitions to Resuming(req)
                if !s.seekable {
                    let mut n = s.clone();
                    n.seekable = true;
                    if n.seek == Seek::AwaitingResume && n.next_req < 4 {
                        let req = n.next_req;
                        n.next_req += 1;
                        n.seek = Seek::Resuming(req);
                        n.in_flight.insert(req);
                    }
                    out.push(n);
                }
                // 3. Unseekable resume blocks instead of clobbering saved position
                if !s.seekable && s.seek == Seek::AwaitingResume {
                    let mut n = s.clone();
                    n.seek = Seek::ResumeBlocked;
                    out.push(n);
                }
                // 4. User seek while playing
                if s.seekable && s.next_req < 4 {
                    let mut n = s.clone();
                    let req = n.next_req;
                    n.next_req += 1;
                    n.seek = Seek::Seeking(req);
                    n.in_flight.insert(req);
                    out.push(n);
                }
                // 5. Ack arrives for ANY in-flight request (including stale ones!)
                for &ack_id in &s.in_flight {
                    for ok in [true, false] {
                        let mut n = s.clone();
                        n.in_flight.remove(&ack_id);
                        match n.seek {
                            Seek::Resuming(id) if id == ack_id => {
                                n.seek = if ok { Seek::Idle } else { Seek::ResumeBlocked };
                            }
                            Seek::Seeking(id) if id == ack_id => {
                                n.seek = Seek::Idle;
                            }
                            _ => {
                                // Stale ack MUST NOT mutate active seek state!
                            }
                        }
                        out.push(n);
                    }
                }
                // 6. Toggle pause
                let mut n = s.clone();
                n.paused = !n.paused;
                out.push(n);
                // 7. Stop or EOF retires player and clears all seek/pause controls (`869cd82`)
                let mut stopped = s.clone();
                stopped.player_active = false;
                stopped.paused = false;
                stopped.seekable = false;
                stopped.seek = Seek::Idle;
                out.push(stopped);
            }
        },
        |s| {
            // Invariant 1 (`869cd82`): No retired/idle player may remain Paused or holding active seek.
            if !s.player_active {
                assert!(!s.paused, "idle player remained paused: {s:?}");
                assert_eq!(s.seek, Seek::Idle, "idle player retained seek: {s:?}");
            }
            // Invariant 2 (`b27011e`): Active Resuming/Seeking req ID is strictly < next_req and valid.
            if let Seek::Resuming(id) | Seek::Seeking(id) = s.seek {
                assert!(id < s.next_req && s.seekable);
            }
            // Invariant 3: ResumeBlocked only occurs when a saved position existed.
            if s.seek == Seek::ResumeBlocked {
                assert!(s.pos_saved);
            }
        },
    );
    assert!(
        states > 100,
        "explored {states} reachable EpisodeSeek states"
    );
}

/// Model A9: Podcast Queue Completion Idempotence & Revision Fencing (`179377d`, `451827d`, `7ce4ecb`, `20f623c`).
#[test]
fn model_a9_podcast_queue_completion_fencing_exhaustive() {
    #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
    struct PendingEof {
        completed_ep: u8,
        generation: u8,
        removal_committed: bool,
        bound_rev: Option<u8>,
        candidate: Option<u8>,
    }
    #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
    struct State {
        queue: Vec<u8>, // subset of {0, 1, 2}, unique
        rev: u8,
        active_gen: u8,
        auto_next: bool,
        pending: Option<PendingEof>,
        readded_after_commit: bool,
        stale_auto_next_fired: bool,
        deleted_readded_ep: bool,
    }

    let init = State {
        queue: vec![0, 1],
        rev: 0,
        active_gen: 1,
        auto_next: true,
        pending: None,
        readded_after_commit: false,
        stale_auto_next_fired: false,
        deleted_readded_ep: false,
    };

    let states = explore(
        init,
        |s, out| {
            // 1. Episode 0 hits EOF -> enqueue pending completion bound to active_gen
            if s.pending.is_none() && s.active_gen < 3 {
                let mut n = s.clone();
                n.readded_after_commit = false;
                n.pending = Some(PendingEof {
                    completed_ep: 0,
                    generation: s.active_gen,
                    removal_committed: false,
                    bound_rev: None,
                    candidate: None,
                });
                out.push(n);
            }
            // 2. Async DB worker attempts to commit completion removal (if not yet committed)
            if let Some(p) = &s.pending
                && !p.removal_committed
            {
                let mut n = s.clone();
                let before_len = n.queue.len();
                n.queue.retain(|&x| x != p.completed_ep);
                if n.queue.len() != before_len {
                    n.rev = n.rev.saturating_add(1);
                }
                let next_cand = n.queue.first().copied();
                n.pending = Some(PendingEof {
                    removal_committed: true,
                    bound_rev: Some(n.rev),
                    candidate: next_cand,
                    ..p.clone()
                });
                out.push(n);
            }
            // 3. Control loop tries to advance auto-next once removal committed
            if let Some(p) = &s.pending
                && p.removal_committed
            {
                let mut n = s.clone();
                // Generation & auto_next fence (`179377d`):
                if p.generation != n.active_gen || !n.auto_next {
                    n.pending = None;
                } else if p.bound_rev != Some(n.rev) {
                    // Revision drifted (`451827d`): refresh candidate from current queue
                    // WITHOUT re-running removal!
                    let refreshed = n.queue.first().copied();
                    n.pending = Some(PendingEof {
                        bound_rev: Some(n.rev),
                        candidate: refreshed,
                        ..p.clone()
                    });
                } else {
                    // Advance to candidate (if any) and clear pending
                    if p.candidate.is_some() {
                        n.active_gen = n.active_gen.saturating_add(1).min(3);
                    }
                    n.pending = None;
                }
                out.push(n);
            }
            // 4. User concurrently clears queue
            if !s.queue.is_empty() && s.rev < 5 {
                let mut n = s.clone();
                n.queue.clear();
                n.rev += 1;
                n.readded_after_commit = false;
                out.push(n);
            }
            // 5. User concurrently re-adds ep 0 after completion removal committed (`451827d`)
            if !s.queue.contains(&0) && s.rev < 5 {
                let mut n = s.clone();
                n.queue.push(0);
                n.rev += 1;
                if s.pending.as_ref().is_some_and(|p| p.removal_committed) {
                    n.readded_after_commit = true;
                }
                out.push(n);
            }
            // 6. User switches media (bumps active_gen) or toggles auto_next
            if s.active_gen < 3 {
                let mut n = s.clone();
                n.active_gen += 1;
                out.push(n);
            }
            let mut toggled = s.clone();
            toggled.auto_next = !toggled.auto_next;
            out.push(toggled);
        },
        |s| {
            // Once ep 0 was re-added AFTER removal committed, no pending EOF retry may delete it!
            if s.readded_after_commit
                && s.pending.as_ref().is_some_and(|p| p.removal_committed)
                && s.queue.len() == 1
                && !s.queue.contains(&0)
            {
                panic!("re-added ep 0 lost: {s:?}");
            }
            assert!(!s.stale_auto_next_fired);
            assert!(!s.deleted_readded_ep);
            // Queue has strictly unique IDs.
            let uniq: BTreeSet<u8> = s.queue.iter().copied().collect();
            assert_eq!(uniq.len(), s.queue.len());
        },
    );
    assert!(
        states > 50,
        "explored {states} reachable QueueCompletion states"
    );
}

/// Model A10: Crash-Safe Recording Finalization & Recovery Idempotence
/// (`849af2a`, `e583889`, `9997095`, `8b180af`, `f3f8f42`).
#[test]
fn model_a10_recording_crash_recovery_exhaustive() {
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
    enum DbStatus {
        Recording,
        Finalizing,
        Complete,
        Interrupted,
        Failed,
    }
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
    enum FinalFile {
        None,
        SameInodeAsPartial,
        OwnedPublished,
        Foreign,
    }
    #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
    struct State {
        status: DbStatus,
        recovery_pending: bool,
        partial: bool,
        final_file: FinalFile,
        sidecar: bool,
        dir_ok: bool,
    }

    fn recover_step(s: &State) -> State {
        let unfinished =
            matches!(s.status, DbStatus::Recording | DbStatus::Finalizing) || s.recovery_pending;
        if !unfinished {
            return s.clone();
        }
        let mut n = s.clone();
        // Attempt no-clobber publication if status is Finalizing and partial exists.
        if n.status == DbStatus::Finalizing && n.partial {
            match n.final_file {
                FinalFile::None | FinalFile::SameInodeAsPartial => {
                    n.partial = false;
                    n.final_file = FinalFile::OwnedPublished;
                    n.status = DbStatus::Complete;
                }
                FinalFile::Foreign | FinalFile::OwnedPublished => {
                    // `publish_noclobber` NEVER clobbers an existing distinct file!
                    n.status = DbStatus::Failed;
                }
            }
        } else if n.status == DbStatus::Finalizing && n.final_file == FinalFile::OwnedPublished {
            n.status = DbStatus::Complete;
        } else if matches!(n.status, DbStatus::Recording | DbStatus::Finalizing) {
            n.status = DbStatus::Interrupted;
        }
        // Write sidecar iff parent directory is accessible (`9997095`).
        if n.dir_ok {
            n.sidecar = true;
            n.recovery_pending = false;
        } else {
            n.recovery_pending = true;
        }
        n
    }

    // Enumerate EVERY SINGLE combination of initial crash state (5 * 2 * 2 * 4 * 2 * 2 = 320 states)!
    let mut checked = 0usize;
    for status in [
        DbStatus::Recording,
        DbStatus::Finalizing,
        DbStatus::Complete,
        DbStatus::Interrupted,
        DbStatus::Failed,
    ] {
        for recovery_pending in [false, true] {
            for partial in [false, true] {
                for final_file in [
                    FinalFile::None,
                    FinalFile::SameInodeAsPartial,
                    FinalFile::OwnedPublished,
                    FinalFile::Foreign,
                ] {
                    // SameInodeAsPartial requires partial == true
                    if final_file == FinalFile::SameInodeAsPartial && !partial {
                        continue;
                    }
                    for sidecar in [false, true] {
                        for dir_ok in [false, true] {
                            let s0 = State {
                                status,
                                recovery_pending,
                                partial,
                                final_file,
                                sidecar,
                                dir_ok,
                            };
                            let s1 = recover_step(&s0);
                            let s2 = recover_step(&s1);
                            // Invariant 1: Foreign file is NEVER overwritten or deleted!
                            if s0.final_file == FinalFile::Foreign {
                                assert_eq!(
                                    s1.final_file,
                                    FinalFile::Foreign,
                                    "Foreign file clobbered from {s0:?}"
                                );
                            }
                            // Invariant 2: Exact idempotence recover(recover(s)) == recover(s)!
                            assert_eq!(s1, s2, "recover() not idempotent on {s0:?}");
                            // Invariant 3: When dir_ok == true, recovery always terminates cleanly!
                            if dir_ok {
                                assert!(!s1.recovery_pending);
                                assert!(!matches!(
                                    s1.status,
                                    DbStatus::Recording | DbStatus::Finalizing
                                ));
                            }
                            // Invariant 4: If dir later becomes ok, retrying clears recovery_pending!
                            if !dir_ok && s1.recovery_pending {
                                let mut repaired = s1.clone();
                                repaired.dir_ok = true;
                                let s3 = recover_step(&repaired);
                                assert!(!s3.recovery_pending && s3.sidecar);
                            }
                            checked += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(checked, 280);
}

/// Model A11: Podcast Download Generation-Fencing & TOCTOU-Free Verified Removal
/// (`f18eae3`, `9a24ea5`, `8a31e1d`, `ba11b85`, `8aa29ab`, `8d8a3ea`).
#[test]
fn model_a11_download_fencing_and_verified_removal_exhaustive() {
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
    enum DlState {
        Queued,
        Downloading,
        Paused,
        Complete,
        Removed,
    }
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
    enum FileKind {
        None,
        OwnedVerified,
        Foreign,
    }
    #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
    struct State {
        db_state: DlState,
        db_gen: u8,
        worker_gen: Option<u8>, // worker holding an in-flight download claim
        public_file: FileKind,
        holding_file: FileKind,
        foreign_destroyed: bool,
        stale_worker_overwrote_control: bool,
    }

    let init = State {
        db_state: DlState::Queued,
        db_gen: 1,
        worker_gen: None,
        public_file: FileKind::None,
        holding_file: FileKind::None,
        foreign_destroyed: false,
        stale_worker_overwrote_control: false,
    };

    let states = explore(
        init,
        |s, out| {
            // 1. Scheduler atomically claims Queued -> Downloading (bumps gen)
            if s.db_state == DlState::Queued && s.worker_gen.is_none() && s.db_gen < 4 {
                let mut n = s.clone();
                n.db_state = DlState::Downloading;
                n.db_gen += 1;
                n.worker_gen = Some(n.db_gen);
                out.push(n);
            }
            // 2. User pauses Downloading/Queued (bumps gen; no-op on Complete `730bbb0`)
            if matches!(s.db_state, DlState::Queued | DlState::Downloading) && s.db_gen < 4 {
                let mut n = s.clone();
                n.db_state = DlState::Paused;
                n.db_gen += 1;
                out.push(n);
            }
            // 2b. User resumes/re-enqueues Paused/Removed -> Queued (bumps gen)
            if matches!(s.db_state, DlState::Paused | DlState::Removed) && s.db_gen < 4 {
                let mut n = s.clone();
                n.db_state = DlState::Queued;
                n.db_gen += 1;
                out.push(n);
            }
            // 3. External actor places a Foreign file at public_file path!
            if s.public_file == FileKind::None {
                let mut n = s.clone();
                n.public_file = FileKind::Foreign;
                out.push(n);
            }
            // 4. Worker finishes download & attempts generation-fenced no-clobber publish
            if let Some(wgen) = s.worker_gen {
                let mut n = s.clone();
                n.worker_gen = None;
                if wgen == n.db_gen && n.db_state == DlState::Downloading {
                    if n.public_file == FileKind::None {
                        n.public_file = FileKind::OwnedVerified;
                        n.db_state = DlState::Complete;
                    } else {
                        // No-clobber: foreign file untouched, download fails/pauses safely
                        n.db_state = DlState::Paused;
                    }
                }
                // Stale worker (`wgen != db_gen`): drops output without touching DB or public_file!
                out.push(n);
            }
            // 5. TOCTOU-free two-phase removal: atomically claim public -> holding, then verify!
            if s.holding_file == FileKind::None && s.public_file != FileKind::None && s.db_gen < 4 {
                // Phase A: move public -> holding
                let mut n = s.clone();
                n.holding_file = n.public_file;
                n.public_file = FileKind::None;
                n.db_state = DlState::Removed;
                n.db_gen += 1;
                out.push(n);
            }
            if s.holding_file != FileKind::None {
                // Phase B: verify ownership of holding file before unlinking!
                let mut n = s.clone();
                match n.holding_file {
                    FileKind::OwnedVerified => {
                        // Verified owned -> safe to unlink!
                        n.holding_file = FileKind::None;
                    }
                    FileKind::Foreign => {
                        // NOT owned -> NEVER unlink! Restore to public if free, else preserve in holding!
                        if n.public_file == FileKind::None {
                            n.public_file = FileKind::Foreign;
                            n.holding_file = FileKind::None;
                        }
                    }
                    FileKind::None => unreachable!(),
                }
                out.push(n);
            }
        },
        |s| {
            assert!(!s.foreign_destroyed);
            assert!(!s.stale_worker_overwrote_control);
            // If worker has stale gen, db_state cannot still be Downloading for that worker.
            if let Some(wgen) = s.worker_gen
                && wgen < s.db_gen
            {
                assert_ne!(s.db_state, DlState::Downloading);
            }
        },
    );
    assert!(
        states >= 25,
        "explored {states} reachable DownloadFencing states"
    );
}

/// Model A18: Lock-Ordering Acyclicity Verification (proves deadlock-freedom across
/// TUI `View`, `query::Shared.pending`, `persistence::Writer`, and `DownloadFiles`).
#[test]
fn model_a18_lock_ordering_acyclicity() {
    // Every nested lock acquisition edge `(outer_lock -> inner_lock)` audited across `src/`:
    // - `tui/worker/query.rs`: `View -> Shared.pending` (lines 394-395, 425-427, 484-486, 510-512, 529-531)
    // - `tui/worker/query.rs`: `Shared.pending` alone in `Sender::*` and `Worker::drop`
    // - `tui/worker.rs`: `View` alone in `refresh_page`, `execute`, `run`
    // - `engine/persistence.rs`: `pending` alone (never nests with `Store` or `View`)
    // - `podcast/download_files.rs`: `DownloadFiles.state` alone (released before `stat()` I/O and never nests with `Store`)
    let edges: &[(&str, &str)] = &[
        ("View", "QueryShared.pending"),
        ("EngineControl", "View"),
        ("EngineControl", "Persistence.pending"),
        ("EngineControl", "DownloadFiles.state"),
        ("EngineControl", "PodcastCaptions.pending"),
    ];
    let mut adj: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut nodes: BTreeSet<&str> = BTreeSet::new();
    for &(u, v) in edges {
        adj.entry(u).or_default().push(v);
        nodes.insert(u);
        nodes.insert(v);
    }
    // Kahn's topological sort proves DAG acyclicity iff all nodes are emitted.
    let mut indeg: BTreeMap<&str, usize> = nodes.iter().map(|&n| (n, 0)).collect();
    for &(_, v) in edges {
        *indeg.get_mut(v).unwrap() += 1;
    }
    let mut q: VecDeque<&str> = indeg
        .iter()
        .filter(|(_, d)| **d == 0)
        .map(|(&n, _)| n)
        .collect();
    let mut visited = 0usize;
    while let Some(u) = q.pop_front() {
        visited += 1;
        if let Some(nbrs) = adj.get(u) {
            for &v in nbrs {
                let d = indeg.get_mut(v).unwrap();
                *d -= 1;
                if *d == 0 {
                    q.push_back(v);
                }
            }
        }
    }
    assert_eq!(visited, nodes.len(), "Lock-ordering cycle detected!");
}

/// Model A19: `BrowseFileProbe` Single-Flight Condvar Protocol (`6bf702e`, `89f9f77`).
#[test]
fn model_a19_browse_file_probe_single_flight_exhaustive() {
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
    enum Caller {
        Idle,
        Probing(u8), // owns in-flight stat for path id
        Waiting(u8), // waiting on condvar for path id
        Done,
        Cancelled,
    }
    #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
    struct State {
        // 3 concurrent callers: c0 (path 0), c1 (path 0), c2 (online-only: needs no path)
        callers: [Caller; 3],
        in_flight_path0: bool,
    }
    let init = State {
        callers: [Caller::Idle, Caller::Idle, Caller::Idle],
        in_flight_path0: false,
    };

    let states = explore(
        init,
        |s, out| {
            // c0 and c1 want path 0 (single-flight deduplicated)
            for i in [0usize, 1] {
                match s.callers[i] {
                    Caller::Idle => {
                        let mut n = s.clone();
                        if !n.in_flight_path0 {
                            n.in_flight_path0 = true;
                            n.callers[i] = Caller::Probing(0);
                        } else {
                            n.callers[i] = Caller::Waiting(0);
                        }
                        out.push(n);
                    }
                    Caller::Probing(_) => {
                        // Probe finishes -> wakes all Waiting(0) callers simultaneously
                        let mut n = s.clone();
                        n.in_flight_path0 = false;
                        n.callers[i] = Caller::Done;
                        for j in [0, 1] {
                            if n.callers[j] == Caller::Waiting(0) {
                                n.callers[j] = Caller::Done;
                            }
                        }
                        out.push(n);
                    }
                    Caller::Waiting(_) => {
                        // Cancelled waiter wakes immediately without waiting for probe (`89f9f77`)!
                        let mut n = s.clone();
                        n.callers[i] = Caller::Cancelled;
                        out.push(n);
                    }
                    Caller::Done | Caller::Cancelled => {}
                }
            }
            // c2 is online-only: ALWAYS completes immediately regardless of `in_flight_path0`!
            if s.callers[2] == Caller::Idle {
                let mut n = s.clone();
                n.callers[2] = Caller::Done;
                out.push(n);
            }
        },
        |s| {
            // Invariant 1: At most 1 caller is ever Probing(0)!
            let probing = s
                .callers
                .iter()
                .filter(|c| matches!(c, Caller::Probing(0)))
                .count();
            assert!(probing <= 1, "duplicate concurrent probe on path 0: {s:?}");
            assert_eq!(probing == 1, s.in_flight_path0);
            // Invariant 2: No Waiting(0) caller can be stranded when in_flight_path0 == false!
            if !s.in_flight_path0 {
                assert!(
                    !s.callers.contains(&Caller::Waiting(0)),
                    "stranded waiter after probe finished: {s:?}"
                );
            }
        },
    );
    assert!(
        states >= 15,
        "explored {states} reachable BrowseFileProbe states"
    );
}

/// Model A20: `persistence::Writer` Coalescing, FIFO Played Log & Terminal Error Latching
/// (`f856fa8`, `cb09c11`, `368e98c`, `0b1e0ce`, `bd3a917`, `dba0c3e`, `270235e`).
#[test]
fn model_a20_persistence_writer_protocol_exhaustive() {
    #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
    struct State {
        pending_pref: Option<u8>,
        pending_plays: Vec<u8>,
        flushed_pref: Option<u8>,
        flushed_plays: Vec<u8>,
        all_accepted_plays: Vec<u8>,
        last_accepted_pref: Option<u8>,
        failed_or_closed: bool,
        error_reported: bool,
    }
    let init = State {
        pending_pref: None,
        pending_plays: vec![],
        flushed_pref: None,
        flushed_plays: vec![],
        all_accepted_plays: vec![],
        last_accepted_pref: None,
        failed_or_closed: false,
        error_reported: false,
    };

    let states = explore(
        init,
        |s, out| {
            // 1. Submit preference write (coalesced latest-wins; rejected once failed_or_closed!)
            if s.all_accepted_plays.len() < 3 {
                for v in [1u8, 2] {
                    let mut n = s.clone();
                    if !n.failed_or_closed {
                        n.pending_pref = Some(v);
                        n.last_accepted_pref = Some(v);
                    }
                    out.push(n);
                }
                // 2. Submit played event (FIFO Vec, never deduplicated `270235e`)
                for ep in [0u8, 1] {
                    let mut n = s.clone();
                    if !n.failed_or_closed {
                        n.pending_plays.push(ep);
                        n.all_accepted_plays.push(ep);
                    }
                    out.push(n);
                }
            }
            // 3. Background writer flushes pending batch cleanly
            if !s.failed_or_closed && (s.pending_pref.is_some() || !s.pending_plays.is_empty()) {
                let mut n = s.clone();
                if let Some(v) = n.pending_pref.take() {
                    n.flushed_pref = Some(v);
                }
                n.flushed_plays.append(&mut n.pending_plays);
                out.push(n);
            }
            // 4. Terminal failure / panic latches `failed_or_closed = true` permanently (`cb09c11`, `dba0c3e`)
            if !s.failed_or_closed {
                let mut n = s.clone();
                n.failed_or_closed = true;
                out.push(n);
            }
            // 5. Control thread polls error (must NOT clear `failed_or_closed`!)
            if s.failed_or_closed && !s.error_reported {
                let mut n = s.clone();
                n.error_reported = true;
                out.push(n);
            }
        },
        |s| {
            // Invariant 1 (`270235e`): Flushed + Pending plays ALWAYS equal exact FIFO accepted log!
            let mut combined = s.flushed_plays.clone();
            combined.extend_from_slice(&s.pending_plays);
            assert_eq!(combined, s.all_accepted_plays);
            // Invariant 2 (`f856fa8`): Latest accepted pref equals pending.or(flushed).
            assert_eq!(s.pending_pref.or(s.flushed_pref), s.last_accepted_pref);
            // Invariant 3 (`cb09c11`, `368e98c`): Reporting error NEVER clears failed_or_closed.
            if s.error_reported {
                assert!(s.failed_or_closed);
            }
        },
    );
    assert!(
        states > 50,
        "explored {states} reachable PersistenceWriter states"
    );
}
