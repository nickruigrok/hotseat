//! Every Seat's lifecycle, above the driver: boot, configure, drive, hand
//! over, pause and destroy.
//!
//! A Seat joins the manager only once its guest said `Ready` and has its
//! settings; a Seat that fails to get there is destroyed at once, so no VM
//! outlives a failed start.
//!
//! A paused Seat's snapshot sits in its own directory under a snapshot
//! root only the host's user can read, and goes when the Seat does. So does
//! a recorded Seat's replay spool, beside it as `<id>.replay`: it lasts
//! across pauses, and the replay can be fetched until the Seat is
//! destroyed.

use std::collections::HashMap;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::future::join_all;
use hotseat_proto::{
    ActionOutcome, CdpTarget, ControlAction, FileOutcome, HostMessage, SeatEvent, SeatId, SeatInfo,
    SeatMode, SeatSpec, SeatStatus, UpdateSeatSpec, file_path_segments,
};

use crate::driver::{RunningSeat, SeatDir, SeatDriver, check_egress, remove_all_blocking};
use crate::guest_conn::{CdpSession, ConnLiveness, GuestConn};
use crate::network::{EgressGuard, EgressRules};
use crate::profiles::{self, ProfileLease};
use crate::replay::{Replay, ReplayError, ReplayRecorder};
use crate::tokens::{
    SignedToken, TokenError, TokenSigner, ViewerClaims, ViewerScope, hex, unix_now,
};
use crate::{HostError, Result};

/// How long a Seat may take to boot and say `Ready`.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a stopping guest gets to stop its app container (up to 6 s
/// for apps that ignore `SIGTERM`), flush its data disk with `sync()`,
/// and hang up by itself before the host kills the VM.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
/// How long `set_mode` waits for the guest to confirm the new mode.
const MODE_CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
/// The largest side of a Seat's screen, as the guest's compositor allows.
const MAX_SCREEN_SIDE: u16 = 4096;
/// The largest device pixel ratio, as the guest's compositor allows.
const MAX_DPR: f32 = 4.0;
/// The least memory a Seat boots with.
const MIN_MEMORY_MB: u32 = 256;
/// The smallest data disk, room for ext4's journal and inodes, the Seat's
/// home and the system directories' writable layers.
const MIN_DISK_MB: u32 = 256;
/// The largest data disk: 1 TiB.
const MAX_DISK_MB: u32 = 1 << 20;
/// The longest image name.
const MAX_IMAGE_LEN: usize = 256;
/// Random bytes in a Seat's id.
const SEAT_ID_BYTES: usize = 8;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One Seat the manager runs.
struct ManagedSeat {
    id: SeatId,
    /// Where the Seat's snapshot goes when it pauses.
    snapshot: PathBuf,
    spec: Mutex<SeatSpec>,
    /// The Seat's egress policy, which its proxy follows live.
    egress: Arc<EgressGuard>,
    /// Its replay, when it records one.
    replay: Option<Arc<ReplayRecorder>>,
    live: Mutex<Live>,
    /// The driver's handle; held across a pause, resume or destroy, so those
    /// never overlap.
    running: tokio::sync::Mutex<Option<Box<dyn RunningSeat>>>,
}

/// What changes as the Seat runs.
#[derive(Debug)]
struct Live {
    status: SeatStatus,
    /// The guest, while the Seat runs.
    conn: Option<Arc<GuestConn>>,
    /// Who drove when the Seat was paused.
    paused_mode: SeatMode,
}

impl ManagedSeat {
    fn info(&self) -> SeatInfo {
        let live = lock(&self.live);
        // A guest that went without the host stopping it took the Seat
        // with it.
        let status = match &live.conn {
            Some(conn) if conn.is_lost() => SeatStatus::Stopped,
            _ => live.status,
        };
        SeatInfo {
            id: self.id.clone(),
            status,
            mode: live
                .conn
                .as_ref()
                .map_or(live.paused_mode, |conn| conn.mode()),
            spec: lock(&self.spec).clone(),
        }
    }

    fn conn(&self) -> Result<Arc<GuestConn>> {
        lock(&self.live)
            .conn
            .clone()
            .ok_or_else(|| HostError::SeatPaused(self.id.clone()))
    }
}

/// Where paused Seats' snapshots go.
#[derive(Debug)]
enum SnapshotRoot {
    /// A directory the host keeps, such as one in its data directory.
    Kept(PathBuf),
    /// A fresh directory of this manager's own, deleted when it drops.
    Own(SeatDir),
}

impl SnapshotRoot {
    fn path(&self) -> &Path {
        match self {
            Self::Kept(path) => path,
            Self::Own(dir) => dir.path(),
        }
    }
}

/// Runs every Seat on one driver.
pub struct SeatManager {
    driver: Arc<dyn SeatDriver>,
    signer: TokenSigner,
    snapshots: SnapshotRoot,
    seats: Mutex<HashMap<SeatId, Arc<ManagedSeat>>>,
    /// Bumped whenever a Seat is added, removed, paused, or resumed.
    lifecycle: tokio::sync::watch::Sender<u64>,
    /// Set once [`SeatManager::shutdown_all`] begins; Seats still booting
    /// then are destroyed instead of joining.
    shutting_down: AtomicBool,
}

impl std::fmt::Debug for SeatManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SeatManager")
            .field("driver", &self.driver.kind())
            .finish_non_exhaustive()
    }
}

impl SeatManager {
    /// A manager running Seats on `driver`, signing viewer tokens with
    /// `signer`, and keeping paused Seats' snapshots in a fresh directory
    /// of its own that only this user can read and that goes when the
    /// manager drops.
    ///
    /// # Errors
    ///
    /// When that directory can't be made.
    pub fn new(driver: Arc<dyn SeatDriver>, signer: TokenSigner) -> Result<Self> {
        Ok(Self::with_root(
            driver,
            signer,
            SnapshotRoot::Own(SeatDir::create()?),
        ))
    }

    /// A manager as [`SeatManager::new`] makes, keeping paused Seats'
    /// snapshots in `dir`, which is made, or narrowed, to be this user's
    /// alone.
    ///
    /// # Errors
    ///
    /// When `dir` can't be made, or is no directory.
    pub fn new_with_snapshots_dir(
        driver: Arc<dyn SeatDriver>,
        signer: TokenSigner,
        dir: &Path,
    ) -> Result<Self> {
        let dir = std::path::absolute(dir)?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        // Never through a link: the snapshots must stay where they're put.
        if !std::fs::symlink_metadata(&dir)?.is_dir() {
            return Err(HostError::Driver(format!(
                "{} is not a directory for snapshots",
                dir.display()
            )));
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        Ok(Self::with_root(driver, signer, SnapshotRoot::Kept(dir)))
    }

    fn with_root(
        driver: Arc<dyn SeatDriver>,
        signer: TokenSigner,
        snapshots: SnapshotRoot,
    ) -> Self {
        let (lifecycle, _) = tokio::sync::watch::channel(0_u64);
        Self {
            driver,
            signer,
            snapshots,
            seats: Mutex::new(HashMap::new()),
            lifecycle,
            shutting_down: AtomicBool::new(false),
        }
    }

    fn note_lifecycle(&self) {
        self.lifecycle
            .send_modify(|tick| *tick = tick.wrapping_add(1));
    }

    /// Waits until no Seat is running or paused: every Seat has either been
    /// destroyed or lost its guest connection unexpectedly.
    pub async fn wait_until_idle(&self) {
        let mut lifecycle = self.lifecycle.subscribe();
        loop {
            lifecycle.borrow_and_update();
            let (stay_alive, open_conns) = {
                let seats = lock(&self.seats);
                let mut stay_alive = false;
                let mut open_conns = Vec::new();
                for seat in seats.values() {
                    let live = lock(&seat.live);
                    match &live.conn {
                        Some(conn) => match conn.liveness() {
                            ConnLiveness::Open => open_conns.push(Box::pin(conn.closed())),
                            ConnLiveness::ExpectedClose => stay_alive = true,
                            ConnLiveness::Lost => {}
                        },
                        None if live.status == SeatStatus::Paused => stay_alive = true,
                        None => {}
                    }
                }
                (stay_alive, open_conns)
            };
            if !stay_alive && open_conns.is_empty() {
                return;
            }
            let any_closed = async {
                if open_conns.is_empty() {
                    std::future::pending::<()>().await;
                } else {
                    let _ = futures_util::future::select_all(open_conns).await;
                }
            };
            tokio::select! {
                result = lifecycle.changed() => {
                    if result.is_err() {
                        return;
                    }
                }
                () = any_closed => {}
            }
        }
    }

    /// The driver's name, as `GET /v1/health` reports it.
    #[must_use]
    pub fn driver_name(&self) -> &'static str {
        self.driver.kind().name()
    }

    /// How many Seats there are.
    #[must_use]
    pub fn seat_count(&self) -> usize {
        lock(&self.seats).len()
    }

    fn seat(&self, id: &SeatId) -> Result<Arc<ManagedSeat>> {
        lock(&self.seats)
            .get(id)
            .cloned()
            .ok_or_else(|| HostError::SeatNotFound(id.clone()))
    }

    /// Boots a Seat with `spec` and waits until its desktop is ready.
    ///
    /// # Errors
    ///
    /// [`HostError::InvalidSpec`] for settings no Seat can run on this
    /// driver, [`HostError::ShuttingDown`] once the host is stopping, or why
    /// the driver or the guest failed; the Seat is destroyed then.
    pub async fn create_seat(&self, spec: SeatSpec) -> Result<SeatInfo> {
        validate_spec(&spec)?;
        let egress = Arc::new(EgressGuard::new(EgressRules::compile(&spec.egress)?));
        check_egress(self.driver.as_ref(), &spec.egress)?;
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(HostError::ShuttingDown);
        }
        let id = new_seat_id()?;
        let replay = if spec.record {
            Some(Arc::new(self.replay_recorder(&id).await?))
        } else {
            None
        };
        let running = self.driver.create(&spec, &egress).await?;
        let tap = replay.as_ref().map(|replay| replay.tap());
        let conn = match boot(running.as_ref(), &spec, tap).await {
            Ok(conn) => conn,
            Err(error) => {
                if let Err(cleanup) = running.destroy().await {
                    tracing::warn!(%cleanup, seat = %id, "destroying a Seat that failed to start failed");
                }
                return Err(error);
            }
        };
        let seat = Arc::new(ManagedSeat {
            snapshot: self.snapshots.path().join(id.as_str()),
            id: id.clone(),
            spec: Mutex::new(spec),
            egress,
            replay,
            live: Mutex::new(Live {
                status: SeatStatus::Running,
                conn: Some(Arc::new(conn)),
                paused_mode: SeatMode::default(),
            }),
            running: tokio::sync::Mutex::new(Some(running)),
        });
        let info = seat.info();
        // Checked under the lock `shutdown_all` takes to list the Seats, so
        // a Seat either joins before and is destroyed by it, or never joins.
        let joined = {
            let mut seats = lock(&self.seats);
            let open = !self.shutting_down.load(Ordering::Acquire);
            if open {
                seats.insert(id.clone(), Arc::clone(&seat));
            }
            open
        };
        if !joined {
            if let Err(error) = stop(&seat).await {
                tracing::warn!(%error, seat = %id, "destroying a Seat that started during shutdown failed");
            }
            return Err(HostError::ShuttingDown);
        }
        self.note_lifecycle();
        tracing::info!(seat = %id, "seat started");
        Ok(info)
    }

    /// A fresh replay spool for `id`, replacing one a host that stopped
    /// without cleaning up left.
    async fn replay_recorder(&self, id: &SeatId) -> Result<ReplayRecorder> {
        let dir = self.snapshots.path().join(format!("{id}.replay"));
        tokio::task::spawn_blocking(move || {
            crate::driver::remove_all(&dir)?;
            ReplayRecorder::create(&dir)
        })
        .await
        .map_err(|error| HostError::Io(std::io::Error::other(error)))?
        .map_err(HostError::from)
    }

    /// Every Seat, by id.
    #[must_use]
    pub fn list_seats(&self) -> Vec<SeatInfo> {
        let seats: Vec<_> = lock(&self.seats).values().cloned().collect();
        let mut infos: Vec<_> = seats.iter().map(|seat| seat.info()).collect();
        infos.sort_by(|a, b| a.id.cmp(&b.id));
        infos
    }

    /// One Seat.
    ///
    /// # Errors
    ///
    /// [`HostError::SeatNotFound`] when there is no such Seat.
    pub fn get_seat(&self, id: &SeatId) -> Result<SeatInfo> {
        Ok(self.seat(id)?.info())
    }

    /// The connection to a running Seat's guest, for its stream and events.
    ///
    /// # Errors
    ///
    /// [`HostError::SeatNotFound`] or [`HostError::SeatPaused`].
    pub fn guest(&self, id: &SeatId) -> Result<Arc<GuestConn>> {
        self.seat(id)?.conn()
    }

    /// Changes a running Seat's theme or egress live. New egress applies
    /// on the host at once, before the guest hears of it: to new
    /// connections, and to open ones it no longer allows, which close.
    ///
    /// # Errors
    ///
    /// [`HostError::InvalidSpec`] for egress that is invalid or the driver
    /// can't enforce, or when there is no such running Seat, or its guest
    /// is gone.
    pub async fn update_seat(&self, id: &SeatId, update: UpdateSeatSpec) -> Result<SeatInfo> {
        let egress = update
            .egress
            .as_ref()
            .map(|egress| {
                let rules = EgressRules::compile(egress)?;
                check_egress(self.driver.as_ref(), egress)?;
                Ok::<_, HostError>((rules, egress.clone()))
            })
            .transpose()?;
        let seat = self.seat(id)?;
        let conn = seat.conn()?;
        if let Some((rules, egress)) = egress {
            // Under the spec's lock, so concurrent updates leave the policy
            // in force and the one reported the same.
            let mut spec = lock(&seat.spec);
            seat.egress.set(rules);
            spec.egress = egress;
        }
        conn.send(&HostMessage::UpdateSeat {
            update: update.clone(),
        })
        .await?;
        if let Some(theme) = update.theme {
            lock(&seat.spec).theme.apply_update(theme);
        }
        Ok(seat.info())
    }

    /// Hands a running Seat to `mode`, as `actor_id`, and waits briefly for
    /// the guest's arbiter to confirm.
    ///
    /// # Errors
    ///
    /// When there is no such running Seat, or its guest is gone or doesn't
    /// confirm the mode in time: [`HostError::GuestDisconnected`] or
    /// [`HostError::GuestTimeout`].
    pub async fn set_mode(
        &self,
        id: &SeatId,
        mode: SeatMode,
        actor_id: String,
        note: Option<String>,
    ) -> Result<SeatInfo> {
        let seat = self.seat(id)?;
        let conn = seat.conn()?;
        let deadline = tokio::time::Instant::now() + MODE_CONFIRM_TIMEOUT;
        let message = HostMessage::SetMode {
            mode,
            actor_id,
            note,
        };
        tokio::select! {
            biased;
            () = conn.closed() => Err(HostError::GuestDisconnected),
            result = tokio::time::timeout_at(deadline, conn.send(&message)) => {
                result.map_err(|_| HostError::GuestTimeout)?
            }
        }?;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        conn.wait_for_mode(mode, remaining).await?;
        Ok(seat.info())
    }

    /// Runs an agent action on a running Seat.
    ///
    /// # Errors
    ///
    /// When there is no such running Seat, or its guest is gone or slow.
    pub async fn act(&self, id: &SeatId, action: ControlAction) -> Result<ActionOutcome> {
        self.guest(id)?.act(action).await
    }

    /// The Seat's replay so far, as an MP4: running, paused or stopped,
    /// until it is destroyed.
    ///
    /// # Errors
    ///
    /// [`HostError::RecordingDisabled`] when the Seat doesn't record,
    /// [`HostError::ReplayEmpty`] before its first video, and
    /// [`HostError::Replay`] when the spool can't be read.
    pub async fn replay(&self, id: &SeatId) -> Result<Replay> {
        let seat = self.seat(id)?;
        let recorder = seat
            .replay
            .clone()
            .ok_or_else(|| HostError::RecordingDisabled(id.clone()))?;
        recorder.snapshot().await.map_err(|error| match error {
            ReplayError::Empty => HostError::ReplayEmpty(id.clone()),
            other => HostError::Replay(other.to_string()),
        })
    }

    /// Writes `data` to `path` under the running Seat user's home, in any
    /// mode, never over a file already there when `no_replace`, and staged
    /// for a drop on the screen rather than put in the home when `drop`;
    /// the bytes written.
    ///
    /// # Errors
    ///
    /// [`HostError::File`] with `invalid_path` for a path that leaves the
    /// directory, `file_exists` for a taken path when `no_replace`, or the
    /// guest's code, and as [`SeatManager::act`].
    pub async fn put_file(
        &self,
        id: &SeatId,
        path: &str,
        data: Vec<u8>,
        no_replace: bool,
        drop: bool,
    ) -> Result<u64> {
        check_file_path(path)?;
        match self
            .guest(id)?
            .put_file(path.to_owned(), data, no_replace, drop)
            .await?
        {
            FileOutcome::PutOk { bytes } => Ok(bytes),
            FileOutcome::Err { code, message } => Err(HostError::File { code, message }),
            FileOutcome::GetOk { .. } => Err(HostError::GuestProtocol(
                "the guest answered a write with a read".to_owned(),
            )),
        }
    }

    /// Reads `path` under the running Seat user's home, in any mode.
    ///
    /// # Errors
    ///
    /// As [`SeatManager::put_file`].
    pub async fn get_file(&self, id: &SeatId, path: &str) -> Result<Vec<u8>> {
        check_file_path(path)?;
        match self.guest(id)?.get_file(path.to_owned()).await? {
            FileOutcome::GetOk { data } => Ok(data),
            FileOutcome::Err { code, message } => Err(HostError::File { code, message }),
            FileOutcome::PutOk { .. } => Err(HostError::GuestProtocol(
                "the guest answered a read with a write".to_owned(),
            )),
        }
    }

    /// Opens a CDP session to the running Seat's browser: to `target`, or
    /// to the browser itself, as CDP clients expect.
    ///
    /// # Errors
    ///
    /// [`HostError::Cdp`] when the guest can't open it, and as
    /// [`SeatManager::act`].
    pub async fn open_cdp(&self, id: &SeatId, target: Option<CdpTarget>) -> Result<CdpSession> {
        self.guest(id)?.open_cdp(target).await
    }

    /// Mints a viewer token for an existing Seat.
    ///
    /// # Errors
    ///
    /// [`HostError::SeatNotFound`], or [`HostError::InvalidRequest`] for a
    /// lifetime out of bounds.
    pub fn create_viewer_token(
        &self,
        id: &SeatId,
        scope: ViewerScope,
        ttl_seconds: u64,
    ) -> Result<SignedToken> {
        let seat = self.seat(id)?;
        self.signer.sign(&seat.id, scope, ttl_seconds, unix_now())
    }

    /// Checks a viewer token for `id`.
    ///
    /// # Errors
    ///
    /// The [`TokenError`] that refused it.
    pub fn verify_viewer_token(
        &self,
        id: &SeatId,
        token: &str,
    ) -> Result<ViewerClaims, TokenError> {
        self.signer.verify(token, id, unix_now())
    }

    /// Stops a Seat and deletes its disk.
    ///
    /// # Errors
    ///
    /// [`HostError::SeatNotFound`], or why the driver failed to destroy it;
    /// the Seat is gone from the manager either way.
    pub async fn destroy_seat(&self, id: &SeatId) -> Result<()> {
        struct NotifyOnDrop<'a>(&'a SeatManager);
        impl Drop for NotifyOnDrop<'_> {
            fn drop(&mut self) {
                self.0.note_lifecycle();
            }
        }

        let seat = lock(&self.seats)
            .remove(id)
            .ok_or_else(|| HostError::SeatNotFound(id.clone()))?;
        let _notify = NotifyOnDrop(self);
        let result = stop(&seat).await;
        tracing::info!(seat = %id, "seat destroyed");
        result
    }

    /// Hibernates a running Seat to disk.
    ///
    /// # Errors
    ///
    /// [`HostError::SnapshotsUnsupported`] when the driver can't, and
    /// otherwise why the Seat couldn't be paused.
    pub async fn pause_seat(&self, id: &SeatId) -> Result<SeatInfo> {
        let seat = self.seat(id)?;
        if !self.driver.supports_snapshots() {
            return Err(HostError::SnapshotsUnsupported(self.driver.kind()));
        }
        let running = seat.running.lock().await;
        let Some(handle) = running.as_ref() else {
            return Err(HostError::SeatNotFound(id.clone()));
        };
        let conn = seat.conn()?;
        // Pausing may take the guest's connection down with it.
        conn.expect_hang_up();
        if let Err(error) = handle.pause(&seat.snapshot).await {
            conn.cancel_expected_hang_up();
            self.note_lifecycle();
            return Err(error);
        }
        let mut live = lock(&seat.live);
        live.status = SeatStatus::Paused;
        live.paused_mode = conn.mode();
        live.conn = None;
        conn.publish_event(SeatEvent::StatusChanged {
            status: SeatStatus::Paused,
        });
        conn.close();
        drop(live);
        self.note_lifecycle();
        Ok(seat.info())
    }

    /// Wakes a paused Seat from its snapshot. The restored Seat replaces the
    /// paused one, whose handle is destroyed: a driver's restore must not
    /// depend on it. The paused Seat's profile passes to the restored one
    /// without ever being free, and goes back to the paused Seat, which
    /// stays paused, when the restored one doesn't start.
    ///
    /// # Errors
    ///
    /// [`HostError::SnapshotsUnsupported`] when the driver can't, and
    /// otherwise why the Seat couldn't be resumed.
    pub async fn resume_seat(&self, id: &SeatId) -> Result<SeatInfo> {
        let seat = self.seat(id)?;
        if !self.driver.supports_snapshots() {
            return Err(HostError::SnapshotsUnsupported(self.driver.kind()));
        }
        let mut running = seat.running.lock().await;
        // Destroyed while this waited for the lock.
        let Some(paused) = running.as_deref() else {
            return Err(HostError::SeatNotFound(id.clone()));
        };
        if lock(&seat.live).status != SeatStatus::Paused {
            return Ok(seat.info());
        }
        let spec = lock(&seat.spec).clone();
        let mut handover = LeaseHandover {
            lease: paused.take_profile_lease(),
            paused,
        };
        let restored = self
            .driver
            .restore(&seat.snapshot, &spec, &seat.egress, &mut handover.lease)
            .await?;
        // Kept here until the restored Seat runs, so it goes back to the
        // paused Seat however this ends before then.
        if let Some(lease) = restored.take_profile_lease() {
            handover.lease = Some(lease);
        }
        let tap = seat.replay.as_ref().map(|replay| replay.tap());
        let conn = match boot(restored.as_ref(), &spec, tap).await {
            Ok(conn) => conn,
            Err(error) => {
                if let Err(cleanup) = restored.destroy().await {
                    tracing::warn!(%cleanup, seat = %id, "destroying a Seat that failed to resume failed");
                }
                return Err(error);
            }
        };
        if let Some(lease) = handover.lease.take() {
            restored.put_profile_lease(lease);
        }
        if let Err(error) = restored.commit_resume() {
            // Reclaim the lease before any `.await` so a cancelled failure
            // still returns it to the paused Seat without dropping the lock.
            if let Some(lease) = restored.take_profile_lease() {
                handover.lease = Some(lease);
            }
            conn.close();
            if let Err(cleanup) = restored.destroy().await {
                tracing::warn!(%cleanup, seat = %id, "destroying a Seat whose resume didn't commit failed");
            }
            return Err(error);
        }
        drop(handover);
        let paused = running.replace(restored);
        {
            let mut live = lock(&seat.live);
            live.status = SeatStatus::Running;
            live.conn = Some(Arc::new(conn));
        }
        self.note_lifecycle();
        if let Some(paused) = paused
            && let Err(error) = paused.destroy().await
        {
            tracing::warn!(%error, seat = %id, "destroying the paused Seat failed");
        }
        Ok(seat.info())
    }

    /// Destroys every Seat at once, as the host stops, and starts no more.
    pub async fn shutdown_all(&self) {
        let ids: Vec<_> = {
            let seats = lock(&self.seats);
            self.shutting_down.store(true, Ordering::Release);
            seats.keys().cloned().collect()
        };
        join_all(ids.iter().map(|id| async move {
            if let Err(error) = self.destroy_seat(id).await {
                tracing::warn!(%error, seat = %id, "destroying a Seat on shutdown failed");
            }
        }))
        .await;
    }
}

/// A paused Seat's profile on its way to the Seat restored from its
/// snapshot. Whatever hasn't reached a restored Seat that runs, when the
/// restore or boot fails or the resume is cancelled midway, goes back to
/// the paused Seat as this drops: the profile is never free in between.
struct LeaseHandover<'a> {
    paused: &'a dyn RunningSeat,
    lease: Option<ProfileLease>,
}

impl Drop for LeaseHandover<'_> {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take() {
            self.paused.put_profile_lease(lease);
        }
    }
}

/// Stops a Seat the manager no longer lists: tells its listeners, lets its
/// guest hang up, destroys it, and deletes its snapshot, if it has one.
async fn stop(seat: &ManagedSeat) -> Result<()> {
    let mut running = seat.running.lock().await;
    let conn = {
        let mut live = lock(&seat.live);
        live.status = SeatStatus::Stopped;
        live.conn.take()
    };
    if let Some(conn) = conn {
        // Claim and publish `Stopped` under the connection lock before
        // shutting down so `Stopped` always precedes `closed` and fires once.
        conn.claim_stop();
        conn.shut_down(SHUTDOWN_GRACE).await;
        conn.close();
    }
    let destroyed = match running.take() {
        Some(running) => running.destroy().await,
        None => Ok(()),
    };
    // Deleted off the async worker, even when the VM couldn't be destroyed.
    let removed = remove_all_blocking(seat.snapshot.clone()).await;
    if let Some(replay) = &seat.replay {
        replay.discard().await;
    }
    destroyed?;
    removed?;
    Ok(())
}

/// Connects to a booted Seat's guest, recording into `tap` if it records,
/// and gives it its settings and the host's time zone, if it has one.
async fn boot(
    running: &dyn RunningSeat,
    spec: &SeatSpec,
    tap: Option<crate::replay::ReplayTap>,
) -> Result<GuestConn> {
    let (conn, _ready) =
        GuestConn::connect_recording(running.transport(), STARTUP_TIMEOUT, tap).await?;
    conn.send(&HostMessage::ConfigureSeat { spec: spec.clone() })
        .await?;
    if let Some(name) = crate::time_zone::host_time_zone() {
        conn.send(&HostMessage::SetTimeZone {
            name,
            offset_minutes: None,
        })
        .await?;
    }
    Ok(conn)
}

/// Refuses a file path that would leave the Seat user's home, or reach a hidden file in it, before
/// it reaches the guest, which checks it again.
fn check_file_path(path: &str) -> Result<()> {
    file_path_segments(path)
        .map(drop)
        .map_err(|error| HostError::File {
            code: "invalid_path".to_owned(),
            message: error.to_string(),
        })
}

/// A fresh, unguessable Seat id: `seat_` and 16 hex digits.
fn new_seat_id() -> Result<SeatId> {
    let mut bytes = [0; SEAT_ID_BYTES];
    getrandom::fill(&mut bytes).map_err(|error| HostError::Random(error.to_string()))?;
    format!("seat_{}", hex(&bytes))
        .parse()
        .map_err(|_| HostError::Random("made an invalid seat id".to_owned()))
}

/// Refuses settings no Seat can run. Types already hold the rest: colors,
/// radii and ids are checked as they are parsed.
fn validate_spec(spec: &SeatSpec) -> Result<()> {
    let viewport = spec.viewport;
    let side = 1..=MAX_SCREEN_SIDE;
    if !side.contains(&viewport.width) || !side.contains(&viewport.height) {
        return Err(HostError::InvalidSpec(format!(
            "the viewport's sides must be between 1 and {MAX_SCREEN_SIDE} pixels"
        )));
    }
    if !(viewport.dpr.is_finite() && viewport.dpr > 0.0 && viewport.dpr <= MAX_DPR) {
        return Err(HostError::InvalidSpec(format!(
            "the viewport's dpr must be above 0 and at most {MAX_DPR}"
        )));
    }
    if spec.resources.vcpus == 0 {
        return Err(HostError::InvalidSpec(
            "a Seat needs at least one vCPU".to_owned(),
        ));
    }
    if spec.resources.memory_mb < MIN_MEMORY_MB {
        return Err(HostError::InvalidSpec(format!(
            "a Seat needs at least {MIN_MEMORY_MB} MiB of memory"
        )));
    }
    if !(MIN_DISK_MB..=MAX_DISK_MB).contains(&spec.resources.disk_mb) {
        return Err(HostError::InvalidSpec(format!(
            "a Seat's disk must be between {MIN_DISK_MB} and {MAX_DISK_MB} MiB"
        )));
    }
    if spec.image.is_empty() || spec.image.len() > MAX_IMAGE_LEN {
        return Err(HostError::InvalidSpec(format!(
            "the image name must be 1 to {MAX_IMAGE_LEN} bytes"
        )));
    }
    if let Some(profile) = &spec.profile {
        profiles::validate_name(profile.as_str())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use hotseat_proto::{Resources, Viewport};

    use super::*;

    #[test]
    fn seat_ids_are_url_safe_and_distinct() {
        let a = new_seat_id().expect("id");
        let b = new_seat_id().expect("id");
        assert_ne!(a, b);
        assert!(a.as_str().starts_with("seat_"));
        assert_eq!(a.as_str().len(), "seat_".len() + SEAT_ID_BYTES * 2);
    }

    #[test]
    fn specs_no_seat_can_run_are_refused() {
        assert!(validate_spec(&SeatSpec::default()).is_ok());
        for disk_mb in [MIN_DISK_MB, MAX_DISK_MB] {
            let spec = SeatSpec {
                resources: Resources {
                    disk_mb,
                    ..Resources::default()
                },
                ..SeatSpec::default()
            };
            assert!(validate_spec(&spec).is_ok(), "{disk_mb} MiB");
        }
        let bad = [
            SeatSpec {
                viewport: Viewport {
                    width: 0,
                    height: 900,
                    dpr: 1.0,
                },
                ..SeatSpec::default()
            },
            SeatSpec {
                viewport: Viewport {
                    width: 5000,
                    height: 900,
                    dpr: 1.0,
                },
                ..SeatSpec::default()
            },
            SeatSpec {
                viewport: Viewport {
                    width: 800,
                    height: 600,
                    dpr: f32::NAN,
                },
                ..SeatSpec::default()
            },
            SeatSpec {
                image: String::new(),
                ..SeatSpec::default()
            },
            SeatSpec {
                resources: Resources {
                    disk_mb: MIN_DISK_MB - 1,
                    ..Resources::default()
                },
                ..SeatSpec::default()
            },
            SeatSpec {
                resources: Resources {
                    disk_mb: MAX_DISK_MB + 1,
                    ..Resources::default()
                },
                ..SeatSpec::default()
            },
            SeatSpec {
                profile: Some("-work".parse().expect("a seat id")),
                ..SeatSpec::default()
            },
        ];
        for spec in bad {
            assert!(
                matches!(validate_spec(&spec), Err(HostError::InvalidSpec(_))),
                "{spec:?}"
            );
        }
    }
}
