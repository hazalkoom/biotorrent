//! Profile ownership and single-request local desktop connections.
//!
//! The lock file is permanent. Unlinking it could let two processes lock different
//! files while using the same database. Only its owner may publish a new endpoint.

mod platform;

use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::time::{sleep, timeout};

use super::browser::{MAX_FRAME_BYTES, NativeRequest, NativeResponse};
use super::os::LaunchIntent;

const STARTUP_WAIT: Duration = Duration::from_secs(4);
const REQUEST_WAIT: Duration = Duration::from_secs(4);
// Allow the enum tag around a full-sized browser message.
const MAX_MESSAGE: usize = MAX_FRAME_BYTES + 256;
const DISCOVERY: &str = "desktop.endpoint";

/// One action for the live desktop, with browser requests still subject to protocol validation.
#[derive(Debug, Serialize, Deserialize)]
pub enum HandoffCommand {
    /// Bring the existing window to the front.
    Focus,
    /// Open a CLI or file-association target.
    Open(LaunchIntent),
    /// Submit a browser request and return its original response to the host.
    Browser(NativeRequest),
}

/// Delivered to the event loop. Ignore a closed reply channel before starting work.
#[derive(Debug)]
pub struct HandoffRequest {
    pub command: HandoffCommand,
    pub reply: oneshot::Sender<NativeResponse>,
    _pending: Option<OwnedSemaphorePermit>,
}

impl HandoffRequest {
    /// Creates a request for direct controller dispatch without a listener queue.
    pub fn new(command: HandoffCommand, reply: oneshot::Sender<NativeResponse>) -> Self {
        Self {
            command,
            reply,
            _pending: None,
        }
    }
}

/// Exclusive ownership of one data directory. Dropping the file releases the lock.
pub struct DesktopOwner {
    _lock: File,
    discovery: PathBuf,
}

/// Only a primary caller may proceed to open a local store for the request.
pub enum DesktopRoute {
    Primary(DesktopOwner),
    Forwarded(NativeResponse),
}

// Fixed-size discovery record. The random public name is independent of the
// server greeting and client capability. Never serialize these into a diagnostic.
struct Endpoint {
    name: u128,
    greeting: [u8; 16],
    capability: [u8; 32],
}

impl Endpoint {
    fn name(&self) -> String {
        format!("{:032x}", self.name)
    }

    fn read(mut reader: impl Read) -> io::Result<Self> {
        let mut name = [0; 16];
        let mut greeting = [0; 16];
        let mut capability = [0; 32];
        reader.read_exact(&mut name)?;
        reader.read_exact(&mut greeting)?;
        reader.read_exact(&mut capability)?;
        Ok(Self {
            name: u128::from_le_bytes(name),
            greeting,
            capability,
        })
    }
}

fn runtime() -> Result<Runtime, String> {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("Could not start desktop communication: {error}"))
}

impl DesktopOwner {
    /// Returns None if another process owns the profile. Other lock errors are fatal.
    pub fn try_acquire(directory: &Path) -> Result<Option<Self>, String> {
        fs::create_dir_all(directory)
            .map_err(|error| format!("Cannot prepare desktop profile: {error}"))?;
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("desktop.lock"))
            .map_err(|error| format!("Cannot open desktop lock: {error}"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => {
                return Err(format!("Cannot lock desktop profile: {error}"));
            }
        }
        let owner = Self {
            _lock: lock,
            discovery: directory.join(DISCOVERY),
        };
        // A previous owner may have exited without running destructors.
        owner
            .unpublish()
            .map_err(|error| format!("Cannot clear stale desktop endpoint: {error}"))?;
        Ok(Some(owner))
    }

    fn unpublish(&self) -> io::Result<()> {
        match fs::remove_file(&self.discovery) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    /// Publishes a private endpoint after binding. The callback must enqueue the
    /// request without blocking. Hold the listener through the final database save.
    pub fn listen(
        self,
        dispatch: impl Fn(HandoffRequest) + Send + 'static,
    ) -> Result<DesktopListener, String> {
        let runtime = runtime()?;
        let mut record = [0; 64];
        getrandom::fill(&mut record).map_err(|_| "Could not generate desktop credentials")?;
        let endpoint = Endpoint::read(&record[..]).map_err(|_| "Invalid desktop credentials")?;
        let mut listener = {
            let _entered = runtime.enter();
            platform::Listener::bind(&endpoint.name())
                .map_err(|error| format!("Cannot bind desktop listener: {error}"))?
        };
        let (stop, stopped) = oneshot::channel();
        let worker = thread::Builder::new()
            .name("desktop-handoff".into())
            .spawn(move || {
                runtime.block_on(async move {
                    // One connection at a time bounds memory and outstanding GUI requests.
                    let serve = async {
                        let pending = Arc::new(Semaphore::new(1));
                        loop {
                            match listener.accept().await {
                                Ok(mut stream) => {
                                    // A disconnected or invalid caller affects only its own connection.
                                    let _ = timeout(
                                        REQUEST_WAIT,
                                        receive(&mut stream, &endpoint, &dispatch, &pending),
                                    )
                                    .await;
                                }
                                Err(_) => sleep(Duration::from_millis(100)).await,
                            }
                        }
                    };
                    tokio::select! { _ = stopped => {}, _ = serve => {} }
                });
            })
            .map_err(|error| format!("Cannot start desktop listener: {error}"))?;
        let listener = DesktopListener {
            owner: self,
            stop: Some(stop),
            worker: Some(worker),
        };
        platform::create_private_file(&listener.owner.discovery)
            .and_then(|mut file| file.write_all(&record))
            .map_err(|error| format!("Cannot publish desktop endpoint: {error}"))?;
        Ok(listener)
    }
}

/// Stops pending communication and joins the worker before releasing the profile.
pub struct DesktopListener {
    owner: DesktopOwner,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for DesktopListener {
    fn drop(&mut self) {
        if let Err(error) = self.owner.unpublish() {
            eprintln!("Cannot remove desktop endpoint ({})", error.kind());
        }
        drop(self.stop.take());
        if self
            .worker
            .take()
            .is_some_and(|worker| worker.join().is_err())
        {
            eprintln!("Desktop listener exited unexpectedly");
        }
    }
}

async fn send_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &impl Serialize,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(|_| io::ErrorKind::InvalidInput)?;
    if bytes.len() > MAX_MESSAGE {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    writer.write_u32_le(bytes.len() as u32).await?;
    writer.write_all(&bytes).await?;
    writer.flush().await
}

async fn read_frame<T: DeserializeOwned>(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<T> {
    let len = reader.read_u32_le().await? as usize;
    if !(1..=MAX_MESSAGE).contains(&len) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).map_err(|_| io::ErrorKind::InvalidData.into())
}

async fn receive(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    endpoint: &Endpoint,
    dispatch: &impl Fn(HandoffRequest),
    pending: &Arc<Semaphore>,
) -> io::Result<()> {
    stream.write_all(&endpoint.greeting).await?;
    let mut capability = [0; 32];
    stream.read_exact(&mut capability).await?;
    if !bool::from(capability.ct_eq(&endpoint.capability)) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let command = read_frame(stream).await?;
    let (reply, response) = oneshot::channel();
    // Retain the slot in the queued event after a timeout. A stalled event loop
    // must not accumulate another expired request on every new connection.
    let permit = Arc::clone(pending)
        .try_acquire_owned()
        .map_err(|_| io::ErrorKind::WouldBlock)?;
    dispatch(HandoffRequest {
        command,
        reply,
        _pending: Some(permit),
    });
    let response = response.await.map_err(|_| io::ErrorKind::BrokenPipe)?;
    send_frame(stream, &response).await
}

async fn forward(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    endpoint: &Endpoint,
    command: &HandoffCommand,
) -> io::Result<NativeResponse> {
    let mut greeting = [0; 16];
    stream.read_exact(&mut greeting).await?;
    if !bool::from(greeting.ct_eq(&endpoint.greeting)) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    stream.write_all(&endpoint.capability).await?;
    send_frame(stream, command).await?;
    read_frame(stream).await
}

/// Synchronously claims a profile or forwards a single action to its desktop.
/// Call from a launcher thread outside a Tokio runtime. A delivery error is
/// ambiguous, so callers must never retry the request through a second path.
pub fn route(directory: &Path, command: &HandoffCommand) -> Result<DesktopRoute, String> {
    if let Some(owner) = DesktopOwner::try_acquire(directory)? {
        return Ok(DesktopRoute::Primary(owner));
    }
    let runtime = runtime()?;
    let discovery = directory.join(DISCOVERY);
    let deadline = tokio::time::Instant::now() + STARTUP_WAIT;
    while tokio::time::Instant::now() < deadline {
        if let Ok(endpoint) = File::open(&discovery).and_then(Endpoint::read)
            && let Ok(Ok(mut stream)) = runtime.block_on(async {
                tokio::time::timeout_at(deadline, platform::connect(&endpoint.name())).await
            })
        {
            return runtime.block_on(async {
                // From here on, no retry is safe. Delivery may precede a lost reply.
                timeout(REQUEST_WAIT, forward(&mut stream, &endpoint, command))
                    .await
                    .map_err(|_| "Desktop timed out. Check the queue before retrying.")?
                    .map(DesktopRoute::Forwarded)
                    .map_err(|_| {
                        "Could not confirm desktop delivery. Check the queue before retrying."
                            .into()
                    })
            });
        }
        // A short-lived offline browser writer can release the lock without listening.
        thread::sleep(Duration::from_millis(40));
        if let Some(owner) = DesktopOwner::try_acquire(directory)? {
            return Ok(DesktopRoute::Primary(owner));
        }
    }
    Err("Desktop is busy or unavailable.".into())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use tokio::io::duplex;

    use super::*;

    struct Profile(PathBuf);

    impl Profile {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "biotorrent-handoff-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock")
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).expect("isolated profile");
            Self(path)
        }

        fn owner(&self) -> DesktopOwner {
            DesktopOwner::try_acquire(&self.0)
                .expect("lock profile")
                .expect("unowned profile")
        }
    }

    impl Drop for Profile {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).expect("remove test profile");
        }
    }

    fn endpoint() -> Endpoint {
        Endpoint::read(&[42; 64][..]).expect("fixed test endpoint")
    }

    fn accepted() -> NativeResponse {
        NativeResponse {
            ok: true,
            id: Some(7),
            message: "accepted".into(),
        }
    }

    #[test]
    fn ownership_is_exclusive_clears_stale_discovery_and_survives_restart() {
        let profile = Profile::new();
        fs::write(profile.0.join(DISCOVERY), b"stale").expect("stale discovery");
        let owner = profile.owner();
        assert!(!profile.0.join(DISCOVERY).exists());
        assert!(
            DesktopOwner::try_acquire(&profile.0)
                .expect("contender")
                .is_none()
        );
        drop(owner);
        assert!(profile.0.join("desktop.lock").is_file());
        let _restarted = profile.owner();
    }

    #[test]
    fn ownership_errors_preserve_an_unusable_profile() {
        let profile = Profile::new();
        let file = profile.0.join("file");
        fs::write(&file, b"keep").expect("fixture");
        assert!(DesktopOwner::try_acquire(&file).is_err());
        assert_eq!(fs::read(file).expect("original file"), b"keep");
    }

    #[test]
    fn live_listener_delivers_repeated_requests_and_releases_ownership() {
        let profile = Profile::new();
        let count = Arc::new(AtomicUsize::new(0));
        let received = Arc::clone(&count);
        let listener = profile
            .owner()
            .listen(move |request| {
                assert!(matches!(request.command, HandoffCommand::Focus));
                received.fetch_add(1, Ordering::Relaxed);
                request.reply.send(accepted()).expect("caller waiting");
            })
            .expect("listener");
        for _ in 0..3 {
            let DesktopRoute::Forwarded(response) =
                route(&profile.0, &HandoffCommand::Focus).expect("route")
            else {
                panic!("secondary became owner");
            };
            assert_eq!(response, accepted());
        }
        assert_eq!(count.load(Ordering::Relaxed), 3);
        drop(listener);
        assert!(!profile.0.join(DISCOVERY).exists());
        assert!(matches!(
            route(&profile.0, &HandoffCommand::Focus),
            Ok(DesktopRoute::Primary(_))
        ));
    }

    #[test]
    fn a_lost_reply_never_replays_a_delivered_command() {
        let profile = Profile::new();
        let count = Arc::new(AtomicUsize::new(0));
        let received = Arc::clone(&count);
        let _listener = profile
            .owner()
            .listen(move |_request| {
                received.fetch_add(1, Ordering::Relaxed);
                // Dropping the reply models acceptance followed by a lost response.
            })
            .expect("listener");
        let error = route(&profile.0, &HandoffCommand::Focus)
            .err()
            .expect("delivery unknown");
        assert!(error.contains("Check the queue"));
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert!(
            DesktopOwner::try_acquire(&profile.0)
                .expect("lock")
                .is_none()
        );
    }

    #[test]
    fn a_short_lived_offline_writer_can_yield_ownership_to_the_desktop() {
        let profile = Profile::new();
        let owner = profile.owner();
        thread::scope(|scope| {
            let pending = scope.spawn(|| route(&profile.0, &HandoffCommand::Focus));
            thread::sleep(Duration::from_millis(80));
            drop(owner);
            assert!(matches!(
                pending.join().expect("launcher"),
                Ok(DesktopRoute::Primary(_))
            ));
        });
        let _restarted = profile.owner();
    }

    #[test]
    fn listener_drop_cancels_an_idle_client_without_waiting_for_the_deadline() {
        let profile = Profile::new();
        let listener = profile
            .owner()
            .listen(|_| panic!("idle client dispatched"))
            .expect("listener");
        let endpoint = File::open(profile.0.join(DISCOVERY))
            .and_then(Endpoint::read)
            .expect("endpoint");
        let runtime = runtime().expect("runtime");
        let mut client = runtime
            .block_on(platform::connect(&endpoint.name()))
            .expect("idle connection");
        let mut greeting = [0; 16];
        runtime.block_on(async {
            timeout(Duration::from_secs(1), client.read_exact(&mut greeting))
                .await
                .expect("listener accepted connection")
                .expect("server greeting");
        });
        assert_eq!(greeting, endpoint.greeting);
        let started = Instant::now();
        drop(listener);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(!profile.0.join(DISCOVERY).exists());
        let _restarted = profile.owner();
    }

    #[tokio::test]
    async fn frame_boundaries_and_invalid_payloads_are_rejected() {
        for bytes in [
            Vec::new(),
            vec![1, 0],
            0u32.to_le_bytes().to_vec(),
            (MAX_MESSAGE as u32 + 1).to_le_bytes().to_vec(),
            [1, 0, 0, 0, b'{'].to_vec(),
            [8, 0, 0, 0, b'{'].to_vec(),
        ] {
            assert!(
                read_frame::<HandoffCommand>(&mut bytes.as_slice())
                    .await
                    .is_err()
            );
        }
        let value = "x".repeat(MAX_MESSAGE - 2);
        let mut bytes = Vec::new();
        send_frame(&mut bytes, &value).await.expect("maximum frame");
        assert_eq!(
            read_frame::<String>(&mut bytes.as_slice())
                .await
                .expect("read maximum"),
            value
        );
        assert_eq!(
            send_frame(&mut Vec::new(), &format!("{value}x"))
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[tokio::test]
    async fn authenticated_frames_round_trip_without_changing_the_command() {
        let endpoint = endpoint();
        let (mut client, mut server) = duplex(MAX_MESSAGE + 4);
        let slots = Arc::new(Semaphore::new(1));
        let dispatch = |request: HandoffRequest| {
            assert!(
                matches!(request.command, HandoffCommand::Open(LaunchIntent::OpenHttpUrl(ref url)) if url == "https://example.invalid/file")
            );
            request.reply.send(accepted()).expect("reply");
        };
        let command = HandoffCommand::Open(LaunchIntent::OpenHttpUrl(
            "https://example.invalid/file".into(),
        ));
        let (received, sent) = tokio::join!(
            receive(&mut server, &endpoint, &dispatch, &slots),
            forward(&mut client, &endpoint, &command)
        );
        received.expect("receiver");
        assert_eq!(sent.expect("response"), accepted());
        assert_eq!(slots.available_permits(), 1);
    }

    #[tokio::test]
    async fn mismatched_capability_never_dispatches_a_command() {
        let endpoint = endpoint();
        let (mut client, mut server) = duplex(256);
        let slots = Arc::new(Semaphore::new(1));
        let dispatch = |_: HandoffRequest| panic!("invalid caller dispatched");
        let caller = async {
            let mut greeting = [0; 16];
            client.read_exact(&mut greeting).await.expect("greeting");
            assert_eq!(greeting, endpoint.greeting);
            client.write_all(&[0; 32]).await.expect("wrong capability");
        };
        let (result, ()) = tokio::join!(receive(&mut server, &endpoint, &dispatch, &slots), caller);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    #[tokio::test]
    async fn mismatched_greeting_does_not_disclose_the_capability() {
        let endpoint = endpoint();
        let (mut client, mut server) = duplex(256);
        server.write_all(&[0; 16]).await.expect("wrong greeting");
        let error = forward(&mut client, &endpoint, &HandoffCommand::Focus)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(
            timeout(Duration::from_millis(20), server.read_u8())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_stalled_event_loop_keeps_at_most_one_expired_request() {
        let endpoint = endpoint();
        let slots = Arc::new(Semaphore::new(1));
        let queued = Mutex::new(Vec::new());
        let dispatch = |request| queued.lock().expect("queue").push(request);
        for _ in 0..3 {
            let (mut client, mut server) = duplex(256);
            let (result, _response) = tokio::join!(
                timeout(
                    Duration::from_millis(100),
                    receive(&mut server, &endpoint, &dispatch, &slots)
                ),
                timeout(
                    Duration::from_millis(100),
                    forward(&mut client, &endpoint, &HandoffCommand::Focus)
                )
            );
            assert!(!matches!(result, Ok(Ok(()))));
            assert_eq!(queued.lock().expect("queue").len(), 1);
        }
        let request = queued
            .lock()
            .expect("queue")
            .pop()
            .expect("one expired request");
        assert!(request.reply.is_closed());
        drop(request);
        assert_eq!(slots.available_permits(), 1);
    }
}
