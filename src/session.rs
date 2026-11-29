//! The task-scoped TV session: observation authority, action delivery,
//! request arbitration, and lifecycle ownership, over any `Device`.
use crate::{
    capture::CapturedImage,
    error::{TvError, outcome},
    metrics::{Metrics, Operation, Outcome, Stage},
    record::{Report as RecordingReport, Request as RecordingRequest},
};
use fs2::FileExt;
use serde::Serialize;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

pub fn diagnostic(stage: &'static str) {
    if std::env::var_os("WEBOS_MCP_DIAGNOSTICS").as_deref() == Some(std::ffi::OsStr::new("1")) {
        eprintln!("webos-mcp: {stage}");
    }
}

pub trait Device: Send {
    /// Open this device's connections. Returns whether visual capture is
    /// available. A device must keep whatever it opened so that `close` can
    /// release it after a failed or cancelled attempt.
    fn establish(
        &mut self,
        metrics: &Metrics,
    ) -> impl std::future::Future<Output = Result<bool, TvError>> + Send;
    fn probe(&mut self) -> impl std::future::Future<Output = Result<(), TvError>> + Send;
    fn send(
        &mut self,
        action: &Action,
    ) -> impl std::future::Future<Output = Result<(), TvError>> + Send;
    fn capture(
        &mut self,
    ) -> impl std::future::Future<Output = Result<CapturedImage, TvError>> + Send;
    fn capture_with_metrics(
        &mut self,
        op: Operation,
        metrics: &Metrics,
    ) -> impl std::future::Future<Output = Result<CapturedImage, TvError>> + Send {
        async move {
            let measurement = metrics.stage(op, Stage::CaptureRequest);
            let result = self.capture().await;
            measurement.finish(outcome(&result));
            result
        }
    }
    fn record(
        &mut self,
        _request: RecordingRequest,
        _directory: PathBuf,
    ) -> impl std::future::Future<Output = Result<RecordingReport, TvError>> + Send {
        async { Err("Recording backend is unavailable".into()) }
    }
    /// Capture a frame and, alongside it, read what the TV reports about
    /// itself. The read must be requested no earlier than this capture's
    /// request, and is returned unfinished: it owns what it needs, so the
    /// session can wait for it after the frame or drop it at any await point.
    /// The session bounds it with `CONTEXT_TIMEOUT` from the start of this
    /// call. A field the device cannot read is `None`; the read never fails
    /// the capture, sends an action, or changes what the TV shows. The
    /// default reads nothing.
    fn capture_with_context(
        &mut self,
        op: Operation,
        metrics: &Metrics,
    ) -> impl std::future::Future<Output = Result<(CapturedImage, ContextRead), TvError>> + Send
    {
        async move {
            let image = self.capture_with_metrics(op, metrics).await?;
            Ok((image, unknown_context()))
        }
    }
    fn close(&mut self) -> impl std::future::Future<Output = Result<(), TvError>> + Send;
}

/// A context read started with a capture and not yet awaited.
pub type ContextRead = std::pin::Pin<Box<dyn std::future::Future<Output = ScreenContext> + Send>>;

/// A read that reports both fields as unknown at once.
pub fn unknown_context() -> ContextRead {
    Box::pin(std::future::ready(ScreenContext::default()))
}

/// What the TV says is in front, read alongside a frame. A black frame cannot
/// tell an HDMI input or protected video from a blank app; this can. It is the
/// TV's own report at about the time of capture, not proof of what the panel
/// shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScreenContext {
    /// The webOS app ID in the foreground, such as an HDMI input's.
    pub foreground_app: Option<String>,
    /// The TV's power state, such as `Active` or `Screen Saver`.
    pub power_state: Option<String>,
}
/// Longest a context read may run, from the start of the capture it is
/// paired with, before an observation reports both fields as unknown.
pub const CONTEXT_TIMEOUT: Duration = Duration::from_secs(2);

type MakeDevice<D> = Arc<dyn Fn() -> D + Send + Sync>;

/// Owns the task-scoped TV session. `D` is the device behind it: the live TV
/// in the server binary, a simulated one in tests.
pub struct SessionOwner<D> {
    requests: Arc<Mutex<()>>,
    state: Arc<Mutex<State<D>>>,
    metrics: Metrics,
    state_dir: StateDir,
    /// Creates a device that owns nothing yet; `connect` then establishes it.
    make: MakeDevice<D>,
}
impl<D> Clone for SessionOwner<D> {
    fn clone(&self) -> Self {
        Self {
            requests: self.requests.clone(),
            state: self.state.clone(),
            metrics: self.metrics.clone(),
            state_dir: self.state_dir.clone(),
            make: self.make.clone(),
        }
    }
}
enum State<D> {
    Disconnected,
    Connected(Box<Connected<D>>),
    Closing(Box<Connected<D>>),
}
struct Connected<D> {
    _lock: File,
    device: D,
    view: View,
    baseline: Option<[u8; 32]>,
    healthy: bool,
    marker: PathBuf,
    /// ID of this session's latest observation taken while delivery was
    /// unresolved; the evidence `acknowledge` asks for.
    uncertain_seen: Option<String>,
}
#[derive(Debug, PartialEq, Eq)]
enum View {
    NeedsObservation,
    Fresh(String),
    Uncertain,
}
#[derive(Clone, Copy)]
pub struct ObserveOptions {
    pub wait: Duration,
    pub change_timeout: Duration,
}
impl Default for ObserveOptions {
    fn default() -> Self {
        Self {
            wait: Duration::ZERO,
            change_timeout: Duration::ZERO,
        }
    }
}
pub enum Action {
    Press { button: String, count: u8 },
    Launch { app_id: String },
}
impl Action {
    fn operation(&self) -> Operation {
        match self {
            Self::Press { .. } => Operation::Press,
            Self::Launch { .. } => Operation::Launch,
        }
    }
}
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VisualChange {
    First,
    Changed,
    Unchanged,
    Black,
}
pub struct Observation {
    pub image: CapturedImage,
    pub id: String,
    pub visual_change: VisualChange,
    pub delivery_unresolved: bool,
    pub context: ScreenContext,
    pub samples: u32,
    pub elapsed_ms: u64,
}
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Sent,
    Unknown,
}
pub struct ActionReport {
    pub delivery: Delivery,
    pub error: Option<TvError>,
    pub observation: Option<Observation>,
    pub observation_error: Option<TvError>,
}
const UNRESOLVED: &str = "An earlier action has unresolved delivery; actions are blocked. Observe the TV, then call tv_acknowledge_delivery with that observation ID if the screen is acceptable. The earlier action is never resent";
/// How long after an unresolved send the session refuses to acknowledge it.
/// An assumption, not a transport guarantee: a button written to a socket that
/// timed out or closed is not expected to reach the TV this much later.
pub const SETTLE: Duration = Duration::from_secs(30);
const TOO_RECENT: &str = "The unresolved action is too recent to acknowledge. Wait until 30 seconds after it was sent, observe the TV again, then retry";

pub(crate) fn observation_id() -> Result<String, &'static str> {
    let mut bytes = [0u8; 16];
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut bytes)
        .map_err(|_| "Could not create observation ID")?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
/// Where the session lock and the durable delivery marker live.
#[derive(Clone)]
pub struct StateDir(Option<PathBuf>);

impl StateDir {
    /// The per-user data directory, including one-time migration of the
    /// marker from the system credential store.
    pub fn platform() -> Self {
        Self(None)
    }

    /// An explicit directory, for tests and simulated devices. Nothing outside
    /// it is read or written.
    pub fn at(directory: PathBuf) -> Self {
        Self(Some(directory))
    }

    fn directory(&self) -> Result<PathBuf, &'static str> {
        let path = match &self.0 {
            Some(directory) => directory.clone(),
            None => directories::ProjectDirs::from("", "", "webos-mcp")
                .ok_or("Local action state is unavailable")?
                .data_local_dir()
                .to_owned(),
        };
        std::fs::create_dir_all(&path).map_err(|_| "Local action state is unavailable")?;
        Ok(path)
    }

    fn marker(&self) -> Result<PathBuf, &'static str> {
        Ok(self.directory()?.join("action-state"))
    }
}

fn read_marker(path: &Path) -> Result<Option<bool>, &'static str> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes != b"C")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("Local action state is unavailable"),
    }
}

/// Make the marker's directory entry durable. Needed once after the file is
/// created, not on every one-byte update of an existing file.
fn sync_marker_directory(path: &Path) -> Result<(), &'static str> {
    #[cfg(unix)]
    File::open(path.parent().ok_or("Local action state is unavailable")?)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| "Could not save local action state")?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Durably update the marker's content. The caller must already have made the
/// file's directory entry durable through `load_or_migrate_marker`.
fn write_marker(path: &Path, pending: bool) -> Result<(), &'static str> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|_| "Could not save local action state")?;
    file.write_all(if pending { b"P" } else { b"C" })
        .map_err(|_| "Could not save local action state")?;
    file.set_len(1)
        .map_err(|_| "Could not save local action state")?;
    file.sync_all()
        .map_err(|_| "Could not save local action state")?;
    file.seek(SeekFrom::Start(0))
        .map_err(|_| "Could not verify local action state")?;
    let mut byte = [0];
    file.read_exact(&mut byte)
        .map_err(|_| "Could not verify local action state")?;
    if byte[0] != if pending { b'P' } else { b'C' } {
        return Err("Could not verify local action state");
    }
    Ok(())
}

/// Time since the marker last changed, which for a pending marker is when its
/// action was about to be sent. A timestamp in the future fails closed.
fn marker_age(path: &Path) -> Result<Duration, &'static str> {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .map_err(|_| "Local action state is unavailable")?
        .elapsed()
        .map_err(|_| "Local action state has a future timestamp")
}

fn unresolved(state_dir: &StateDir) -> Result<bool, &'static str> {
    load_or_migrate_marker(&state_dir.marker()?, || {
        if state_dir.0.is_some() {
            return Ok(false);
        }
        let entry = keyring::Entry::new("webos-mcp", "action-pending")
            .map_err(|_| "Secure action state is unavailable")?;
        match entry.get_password() {
            Ok(value) if value == "clear" => Ok(false),
            Ok(_) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(_) => Err("Could not migrate secure action state"),
        }
    })
}

fn load_or_migrate_marker(
    path: &Path,
    legacy: impl FnOnce() -> Result<bool, &'static str>,
) -> Result<bool, &'static str> {
    let pending = match read_marker(path)? {
        Some(pending) => pending,
        None => {
            let pending = legacy()?;
            write_marker(path, pending)?;
            pending
        }
    };
    // Once per load, so later one-byte updates need only sync the file.
    sync_marker_directory(path)?;
    Ok(pending)
}

/// Clear the durable delivery guard after the user has checked the TV.
///
/// This path needs no evidence: a person accepts the risk that a late button
/// could still arrive. `SessionOwner::acknowledge` is the in-session path, which
/// asks for a fresh look and a settle delay instead. The caller must hold the
/// session lock so no connected session is using the marker.
pub fn acknowledge_delivery(
    state_dir: &StateDir,
    _lock: &File,
    confirmed: impl FnOnce() -> Result<bool, &'static str>,
) -> Result<Acknowledgement, &'static str> {
    acknowledge_marker(&state_dir.marker()?, unresolved(state_dir)?, confirmed)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Acknowledgement {
    NothingUnresolved,
    Declined,
    Cleared,
}

fn acknowledge_marker(
    path: &Path,
    pending: bool,
    confirmed: impl FnOnce() -> Result<bool, &'static str>,
) -> Result<Acknowledgement, &'static str> {
    if !pending {
        return Ok(Acknowledgement::NothingUnresolved);
    }
    if !confirmed()? {
        return Ok(Acknowledgement::Declined);
    }
    write_marker(path, false)?;
    sync_marker_directory(path)?;
    Ok(Acknowledgement::Cleared)
}
pub fn acquire_lock(state_dir: &StateDir) -> Result<File, &'static str> {
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(state_dir.directory()?.join("session.lock"))
        .map_err(|_| "Could not acquire the TV session lock")?;
    lock.try_lock_exclusive()
        .map_err(|_| "Another server owns the TV session")?;
    Ok(lock)
}

impl<D: Device + 'static> SessionOwner<D> {
    pub fn new(
        metrics: Metrics,
        state_dir: StateDir,
        make: impl Fn() -> D + Send + Sync + 'static,
    ) -> Self {
        Self {
            requests: Arc::new(Mutex::new(())),
            state: Arc::new(Mutex::new(State::Disconnected)),
            metrics,
            state_dir,
            make: Arc::new(make),
        }
    }
    pub async fn connect(&self) -> Result<&'static str, TvError> {
        let _request = self.requests.try_lock().map_err(|_| "TV session is busy")?;
        let mut state = self.state.lock().await;
        match &mut *state {
            State::Closing(_) => {
                return Err(TvError::failure(
                    "TV cleanup is incomplete; call tv_disconnect, and restart the MCP server if it cannot confirm cleanup",
                ));
            }
            State::Connected(s) => {
                if !s.healthy || s.device.probe().await.is_err() {
                    s.healthy = false;
                    if s.view != View::Uncertain {
                        s.view = View::NeedsObservation;
                    }
                    return Err(TvError::failure(
                        "TV connection is stale; disconnect, reconnect and observe again",
                    ));
                }
                return Ok("TV is already connected");
            }
            State::Disconnected => {}
        }
        let lock = acquire_lock(&self.state_dir)?;
        let pending = unresolved(&self.state_dir)?;
        let marker = self.state_dir.marker()?;
        // Setup owns its resources in `Closing` until `finish_setup` resolves it,
        // so a cancelled setup keeps whatever the device had opened.
        *state = State::Closing(Box::new(Connected {
            _lock: lock,
            device: (self.make)(),
            view: if pending {
                View::Uncertain
            } else {
                View::NeedsObservation
            },
            baseline: None,
            healthy: true,
            marker,
            uncertain_seen: None,
        }));
        let State::Closing(s) = &mut *state else {
            unreachable!()
        };
        let established = s.device.establish(&self.metrics).await;
        let has_capture = state.finish_setup(established).await?;
        Ok(if pending {
            "Connected; an earlier action has unresolved delivery and actions are blocked. Observe the TV, then call tv_acknowledge_delivery with that observation ID if the screen is acceptable."
        } else if has_capture {
            "Connected; capture is configured. Observe before acting."
        } else {
            "Connected; visual capture is unavailable. Actions are blocked."
        })
    }
}

impl<D: Device> State<D> {
    /// Resolve a setup attempt that ran to completion. A known failure releases
    /// what it owns and returns to `Disconnected` only when cleanup is confirmed.
    /// A cancelled setup never reaches this and stays `Closing`.
    async fn finish_setup<T>(&mut self, result: Result<T, TvError>) -> Result<T, TvError> {
        let State::Closing(s) = self else {
            unreachable!()
        };
        match result {
            Ok(value) => {
                let State::Closing(s) = std::mem::replace(self, State::Disconnected) else {
                    unreachable!()
                };
                *self = State::Connected(s);
                Ok(value)
            }
            Err(error) => {
                if s.device.close().await.is_ok() {
                    *self = State::Disconnected;
                }
                Err(error)
            }
        }
    }
}

impl<D: Device + 'static> SessionOwner<D> {
    pub fn start_keepalive(&self) -> tokio::task::JoinHandle<()> {
        let owner = Arc::downgrade(&self.state);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(15)).await;
                let Some(owner) = owner.upgrade() else { break };
                let Ok(mut state) = owner.try_lock() else {
                    continue;
                };
                let State::Connected(s) = &mut *state else {
                    continue;
                };
                if s.healthy && s.device.probe().await.is_err() {
                    s.healthy = false;
                    if s.view != View::Uncertain {
                        s.view = View::NeedsObservation;
                    }
                }
            }
        })
    }
    async fn observe_locked(
        s: &mut Connected<D>,
        options: ObserveOptions,
        metrics: &Metrics,
        op: Operation,
    ) -> Result<Observation, TvError> {
        let started = Instant::now();
        let uncertain = s.view == View::Uncertain;
        if !uncertain {
            s.view = View::NeedsObservation;
        }
        tokio::time::sleep(options.wait).await;
        let sample_start = Instant::now();
        let mut samples = 0;
        let mut recovered = false;
        // Each sample carries its own context read, started with its capture.
        // Only the returned sample's read is kept; the others are dropped
        // before the next capture starts, so at most one is held at a time.
        let (image, visual_change, read, read_deadline) = loop {
            let read_deadline = tokio::time::Instant::now() + CONTEXT_TIMEOUT;
            let (mut image, read) = s.device.capture_with_context(op, metrics).await?;
            recovered |= image.recovered;
            image.recovered = recovered;
            samples += 1;
            let change = if image.all_black {
                VisualChange::Black
            } else {
                match s.baseline {
                    None => VisualChange::First,
                    Some(hash) if hash == image.fingerprint => VisualChange::Unchanged,
                    Some(_) => VisualChange::Changed,
                }
            };
            if change != VisualChange::Unchanged
                || samples >= 4
                || sample_start.elapsed() >= options.change_timeout
            {
                break (image, change, read, read_deadline);
            }
            tokio::time::sleep(
                Duration::from_millis(150).min(
                    options
                        .change_timeout
                        .saturating_sub(sample_start.elapsed()),
                ),
            )
            .await;
            if sample_start.elapsed() >= options.change_timeout {
                break (image, change, read, read_deadline);
            }
            drop(read);
        };
        // Best effort, paired with the returned frame. A failed or slow read
        // costs only these fields: the frame and its ID are still returned,
        // and nothing here touches delivery state. The stage measures what
        // the read adds after the frame; a read already finished is kept even
        // when the capture outlasted the bound.
        let measurement = metrics.stage(op, Stage::ContextRead);
        let context = match tokio::time::timeout_at(read_deadline, read).await {
            Ok(context) => {
                let complete = context.foreground_app.is_some() && context.power_state.is_some();
                measurement.finish(if complete {
                    Outcome::Success
                } else {
                    Outcome::Failure
                });
                context
            }
            Err(_) => {
                measurement.finish(Outcome::Timeout);
                ScreenContext::default()
            }
        };
        let id = observation_id()?;
        s.baseline = Some(image.fingerprint);
        if uncertain {
            s.uncertain_seen = Some(id.clone());
        } else {
            s.view = View::Fresh(id.clone());
        }
        Ok(Observation {
            image,
            id,
            visual_change,
            delivery_unresolved: uncertain,
            context,
            samples,
            elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        })
    }
    pub async fn observe(&self, options: ObserveOptions) -> Result<Observation, TvError> {
        let _request = self.requests.try_lock().map_err(|_| "TV session is busy")?;
        let mut state = self.state.lock().await;
        match &mut *state {
            State::Connected(s) => {
                Self::observe_locked(s, options, &self.metrics, Operation::Observe).await
            }
            State::Closing(_) => Err(TvError::failure("TV cleanup is incomplete")),
            State::Disconnected => Err(TvError::failure("TV is disconnected")),
        }
    }
    pub async fn act(
        &self,
        action: Action,
        id: &str,
        observe: Option<ObserveOptions>,
    ) -> Result<ActionReport, TvError> {
        let _request = self.requests.try_lock().map_err(|_| "TV session is busy")?;
        let mut state = self.state.lock().await;
        let s = match &mut *state {
            State::Connected(s) => s,
            State::Closing(_) => return Err(TvError::failure("TV cleanup is incomplete")),
            State::Disconnected => return Err(TvError::failure("TV is disconnected")),
        };
        match &s.view {
            View::Fresh(current) if current == id => {}
            View::Fresh(_) => {
                return Err(TvError::failure(
                    "Observation ID is stale; observe before acting",
                ));
            }
            View::NeedsObservation => {
                return Err(TvError::failure("Observe the TV before an action"));
            }
            View::Uncertain => return Err(TvError::failure(UNRESOLVED)),
        }
        if !s.healthy {
            return Err(TvError::failure(
                "TV connection is stale; disconnect, reconnect and observe again",
            ));
        }
        s.view = View::NeedsObservation;
        let op = action.operation();
        let measurement = self.metrics.stage(op, Stage::InputConnection);
        let probe = s.device.probe().await;
        measurement.finish(outcome(&probe));
        if let Err(error) = probe {
            s.healthy = false;
            return Err(error);
        }
        // Persist before any send; cancellation after this point blocks further actions.
        if let Err(error) = write_marker(&s.marker, true) {
            // Nothing was sent, so this session stays usable after a new
            // observation. The file may still hold a pending byte; restore it
            // when possible, and otherwise a restart fails closed.
            let _ = write_marker(&s.marker, false);
            return Err(error.into());
        }
        s.view = View::Uncertain;
        s.uncertain_seen = None;
        let measurement = self.metrics.stage(op, Stage::CommandDelivery);
        let sent = s.device.send(&action).await;
        measurement.finish(outcome(&sent));
        if let Err(error) = sent {
            return Ok(ActionReport {
                delivery: Delivery::Unknown,
                error: Some(error),
                observation: None,
                observation_error: None,
            });
        }
        if let Err(error) = write_marker(&s.marker, false) {
            return Ok(ActionReport {
                delivery: Delivery::Unknown,
                error: Some(error.into()),
                observation: None,
                observation_error: None,
            });
        }
        s.view = View::NeedsObservation;
        let (observation, observation_error) = match observe {
            Some(options) => match Self::observe_locked(s, options, &self.metrics, op).await {
                Ok(o) => (Some(o), None),
                Err(e) => (None, Some(e)),
            },
            None => (None, None),
        };
        Ok(ActionReport {
            delivery: Delivery::Sent,
            error: None,
            observation,
            observation_error,
        })
    }
    /// Clear an unresolved delivery from inside the session, without resending.
    ///
    /// Requires what a careless caller cannot supply by accident: the ID of an
    /// observation this session took while the delivery was unresolved, a
    /// healthy connection, and `SETTLE` since the action was sent. Afterwards
    /// the session needs a new observation before any action.
    pub async fn acknowledge(&self, id: &str) -> Result<&'static str, TvError> {
        let _request = self.requests.try_lock().map_err(|_| "TV session is busy")?;
        let mut state = self.state.lock().await;
        let s = match &mut *state {
            State::Connected(s) => s,
            State::Closing(_) => return Err(TvError::failure("TV cleanup is incomplete")),
            State::Disconnected => return Err(TvError::failure("TV is disconnected")),
        };
        if s.view != View::Uncertain {
            return Ok("No action delivery is unresolved; nothing was changed.");
        }
        if !s.healthy {
            return Err(TvError::failure(
                "TV connection is stale; disconnect, reconnect and observe again",
            ));
        }
        match &s.uncertain_seen {
            Some(seen) if seen == id => {}
            Some(_) => {
                return Err(TvError::failure(
                    "Observation ID is stale; observe the TV again before acknowledging",
                ));
            }
            None => {
                return Err(TvError::failure(
                    "Observe the TV in this session before acknowledging the unresolved action",
                ));
            }
        }
        if marker_age(&s.marker)? < SETTLE {
            return Err(TvError::failure(TOO_RECENT));
        }
        write_marker(&s.marker, false)?;
        s.view = View::NeedsObservation;
        s.uncertain_seen = None;
        Ok(
            "Unresolved delivery acknowledged; the earlier action was not resent. Observe the TV before the next action.",
        )
    }
    pub async fn record(&self, request: RecordingRequest) -> Result<RecordingReport, TvError> {
        let _request = self.requests.try_lock().map_err(|_| "TV session is busy")?;
        let mut state = self.state.lock().await;
        match &mut *state {
            State::Connected(s) => s.device.record(request, self.state_dir.directory()?).await,
            State::Closing(_) => Err("TV cleanup is incomplete".into()),
            State::Disconnected => Err("TV is disconnected".into()),
        }
    }

    pub async fn disconnect(&self) -> Result<&'static str, TvError> {
        let _request = self.requests.try_lock().map_err(|_| "TV session is busy")?;
        self.close().await
    }
    /// Disconnect when the front end stops. Unlike a `tv_disconnect` call this
    /// waits for the request in flight to let go instead of reporting busy:
    /// the front end has already cancelled it, and nothing else can release
    /// the session.
    pub async fn shutdown(&self) -> Result<&'static str, TvError> {
        let _request = self.requests.lock().await;
        self.close().await
    }
    async fn close(&self) -> Result<&'static str, TvError> {
        let mut state = self.state.lock().await;
        if matches!(&*state, State::Disconnected) {
            return Ok("TV is already disconnected");
        }
        if matches!(&*state, State::Connected(_)) {
            let State::Connected(s) = std::mem::replace(&mut *state, State::Disconnected) else {
                unreachable!()
            };
            *state = State::Closing(s);
        }
        let State::Closing(s) = &mut *state else {
            unreachable!()
        };
        let measurement = self
            .metrics
            .stage(Operation::Disconnect, Stage::ConnectionCleanup);
        let closed = s.device.close().await;
        measurement.finish(outcome(&closed));
        closed?;
        *state = State::Disconnected;
        Ok("TV disconnected")
    }
}

#[cfg(test)]
mod tests;
