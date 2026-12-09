//! Every Seat's lifecycle, above the driver: boot, configure, drive, hand
//! over, pause and destroy.
//!
//! A Seat joins the manager only once its guest said `Ready` and has its
//! settings; a Seat that fails to get there is destroyed at once, so no VM
//! outlives a failed start.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hotseat_proto::{
    ActionOutcome, ControlAction, HostMessage, SeatEvent, SeatId, SeatInfo, SeatMode, SeatSpec,
    SeatStatus, UpdateSeatSpec,
};

use crate::driver::{RunningSeat, SeatDriver, check_egress};
use crate::guest_conn::GuestConn;
use crate::tokens::{
    SignedToken, TokenError, TokenSigner, ViewerClaims, ViewerScope, hex, unix_now,
};
use crate::{HostError, Result};

/// How long a Seat may take to boot and say `Ready`.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a stopping guest gets to hang up by itself.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);
/// How long `set_mode` waits for the guest to confirm the new mode.
const MODE_CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
/// The largest side of a Seat's screen, as the guest's compositor allows.
const MAX_SCREEN_SIDE: u16 = 4096;
/// The largest device pixel ratio, as the guest's compositor allows.
const MAX_DPR: f32 = 4.0;
/// The least memory a Seat boots with.
const MIN_MEMORY_MB: u32 = 256;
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
    spec: Mutex<SeatSpec>,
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

/// Runs every Seat on one driver.
pub struct SeatManager {
    driver: Arc<dyn SeatDriver>,
    signer: TokenSigner,
    seats: Mutex<HashMap<SeatId, Arc<ManagedSeat>>>,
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
    /// `signer`.
    #[must_use]
    pub fn new(driver: Arc<dyn SeatDriver>, signer: TokenSigner) -> Self {
        Self {
            driver,
            signer,
            seats: Mutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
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
        check_egress(self.driver.as_ref(), &spec.egress)?;
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(HostError::ShuttingDown);
        }
        let id = new_seat_id()?;
        let running = self.driver.create(&spec).await?;
        let conn = match boot(running.as_ref(), &spec).await {
            Ok(conn) => conn,
            Err(error) => {
                if let Err(cleanup) = running.destroy().await {
                    tracing::warn!(%cleanup, seat = %id, "destroying a Seat that failed to start failed");
                }
                return Err(error);
            }
        };
        let seat = Arc::new(ManagedSeat {
            id: id.clone(),
            spec: Mutex::new(spec),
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
        tracing::info!(seat = %id, "seat started");
        Ok(info)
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

    /// Changes a running Seat's theme or egress live.
    ///
    /// # Errors
    ///
    /// [`HostError::InvalidSpec`] for egress the driver can't enforce, or
    /// when there is no such running Seat, or its guest is gone.
    pub async fn update_seat(&self, id: &SeatId, update: UpdateSeatSpec) -> Result<SeatInfo> {
        if let Some(egress) = &update.egress {
            check_egress(self.driver.as_ref(), egress)?;
        }
        let seat = self.seat(id)?;
        let conn = seat.conn()?;
        conn.send(&HostMessage::UpdateSeat {
            update: update.clone(),
        })
        .await?;
        {
            let mut spec = lock(&seat.spec);
            if let Some(theme) = update.theme {
                spec.theme.apply_update(theme);
            }
            if let Some(egress) = update.egress {
                spec.egress = egress;
            }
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
        let seat = lock(&self.seats)
            .remove(id)
            .ok_or_else(|| HostError::SeatNotFound(id.clone()))?;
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
        if let Err(error) = handle.pause(&snapshot_dir(id)).await {
            conn.cancel_expected_hang_up();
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
        Ok(seat.info())
    }

    /// Wakes a paused Seat from its snapshot. The restored Seat replaces the
    /// paused one, whose handle is destroyed: a driver's restore must not
    /// depend on it.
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
        if running.is_none() {
            return Err(HostError::SeatNotFound(id.clone()));
        }
        if lock(&seat.live).status != SeatStatus::Paused {
            return Ok(seat.info());
        }
        let spec = lock(&seat.spec).clone();
        let restored = self.driver.restore(&snapshot_dir(id), &spec).await?;
        let conn = match boot(restored.as_ref(), &spec).await {
            Ok(conn) => conn,
            Err(error) => {
                if let Err(cleanup) = restored.destroy().await {
                    tracing::warn!(%cleanup, seat = %id, "destroying a Seat that failed to resume failed");
                }
                return Err(error);
            }
        };
        if let Some(paused) = running.replace(restored)
            && let Err(error) = paused.destroy().await
        {
            tracing::warn!(%error, seat = %id, "destroying the paused Seat failed");
        }
        {
            let mut live = lock(&seat.live);
            live.status = SeatStatus::Running;
            live.conn = Some(Arc::new(conn));
        }
        Ok(seat.info())
    }

    /// Destroys every Seat, as the host stops, and starts no more.
    pub async fn shutdown_all(&self) {
        let ids: Vec<_> = {
            let seats = lock(&self.seats);
            self.shutting_down.store(true, Ordering::Release);
            seats.keys().cloned().collect()
        };
        for id in ids {
            if let Err(error) = self.destroy_seat(&id).await {
                tracing::warn!(%error, seat = %id, "destroying a Seat on shutdown failed");
            }
        }
    }
}

/// Stops a Seat the manager no longer lists: tells its listeners, lets its
/// guest hang up, and destroys it.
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
    match running.take() {
        Some(running) => running.destroy().await,
        None => Ok(()),
    }
}

/// Connects to a booted Seat's guest and gives it its settings.
async fn boot(running: &dyn RunningSeat, spec: &SeatSpec) -> Result<GuestConn> {
    let (conn, _ready) = GuestConn::connect(running.transport(), STARTUP_TIMEOUT).await?;
    conn.send(&HostMessage::ConfigureSeat { spec: spec.clone() })
        .await?;
    Ok(conn)
}

/// Where a Seat's snapshot goes when it pauses.
fn snapshot_dir(id: &SeatId) -> PathBuf {
    std::env::temp_dir()
        .join("hotseat-snapshots")
        .join(id.as_str())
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
    if spec.image.is_empty() || spec.image.len() > MAX_IMAGE_LEN {
        return Err(HostError::InvalidSpec(format!(
            "the image name must be 1 to {MAX_IMAGE_LEN} bytes"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use hotseat_proto::Viewport;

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
        ];
        for spec in bad {
            assert!(
                matches!(validate_spec(&spec), Err(HostError::InvalidSpec(_))),
                "{spec:?}"
            );
        }
    }
}
