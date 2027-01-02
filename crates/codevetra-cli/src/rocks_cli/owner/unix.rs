use crate::mcp_handler::continuation::{Forwarding, NestedDispatch};
use std::fmt::Write as _;
use std::{
    fs,
    future::Future,
    io,
    os::unix::fs::{DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

#[cfg(test)]
use codevetra_mcp::ToolErrorCode;
use codevetra_mcp::{ToolCall, ToolCallContext, ToolError, ToolHandler, ToolResult};
use futures_util::{StreamExt as _, stream::FuturesUnordered};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
    net::{UnixListener, UnixStream},
    sync::watch,
};

const FRAME_LIMIT_EXCEEDED: &str = "native owner frame exceeded its bound";
const REQUEST_BYTES: usize = 64 * 1024;
const RESPONSE_BYTES: usize = 2 * 1024 * 1024 + 4096;
const CONNECTIONS: usize = 8;
// All listeners in this process share the original eight-connection admission.
static ADMISSION: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(CONNECTIONS);
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const PROTOCOL_VERSION: u8 = 5;
// Released updaters need the identity probe and the installed CLI's plain status.
const PREVIOUS_PROTOCOL_VERSION: u8 = 4;
const MAXIMUM_REQUEST_MILLIS: u32 = 300_000;
const OWNER_INSTANCE_BYTES: usize = 16;
const HEX_DIGITS_PER_BYTE: usize = 2;
const LOCAL_SOCKET_PATH_BYTES: usize = 100;
const PRIVATE_DIRECTORY_MODE: u32 = 0o700;
const PRIVATE_SOCKET_MODE: u32 = 0o600;
const GROUP_AND_OTHER_PERMISSIONS: u32 = 0o077;

// The client samples a relative timeout before transit and half-closes on
// expiry. Leave time for the owner's deadline result to reach it first.
fn owner_work_millis(timeout_millis: u32) -> u32 {
    let reserve = super::REPLY_HEADROOM_MILLIS.min(timeout_millis / 2);
    timeout_millis.saturating_sub(reserve)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    project: String,
    expected_owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    macro_job_base: Option<u64>,
    tool: String,
    arguments: Map<String, Value>,
    timeout_millis: u32,
    tool_ceiling: Option<Vec<String>>,
    /// The caller may store nothing. It is sent only when set: an owner that does
    /// not know the field closes the connection, so a read-only client never
    /// runs on an owner that would record its calls.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    read_only: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    Ok {
        owner_instance: String,
        result: ToolResult,
    },
    Error(ToolError),
}

impl Reply {
    async fn send(&self, stream: &mut UnixStream) {
        self.send_result(stream, false).await;
    }

    async fn send_result(&self, stream: &mut UnixStream, scoped_listing: bool) {
        let bytes = match codevetra_mcp::encode_bounded_json(self, RESPONSE_BYTES) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                let error = Self::Error(super::transport_error(if scoped_listing {
                    "native_owner_output_too_large: scoped files exceed the owner response frame. Reduce limit or narrow dir."
                } else {
                    "native_owner_output_too_large: response exceeds the owner transport bound; narrow pathFilter or maxChangedFiles, or request lowTokens for a summary"
                }));
                let Ok(Some(bytes)) = codevetra_mcp::encode_bounded_json(&error, RESPONSE_BYTES)
                else {
                    return;
                };
                bytes
            }
            Err(_) => return,
        };
        let _ = tokio::time::timeout(IO_TIMEOUT, write_bytes(stream, &bytes)).await;
    }
}

pub(crate) struct OwnerClient {
    stream: UnixStream,
    project: String,
    pub(super) peer: super::OwnerPeer,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ConnectPurpose {
    Client,
    WatcherIdentity,
}

impl OwnerClient {
    pub(crate) async fn connect(root: &Path) -> Result<Option<Self>, String> {
        Self::connect_for(root, ConnectPurpose::Client).await
    }

    pub(super) async fn connect_for(
        root: &Path,
        purpose: ConnectPurpose,
    ) -> Result<Option<Self>, String> {
        let (path, project, uid) = endpoint(root)?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(unavailable()),
        };
        if !metadata.file_type().is_socket() || metadata.uid() != uid {
            return Err("native project owner endpoint is unsafe".to_owned());
        }
        // A listener can retire with our connection still queued. Linux reports
        // a reset at connect and macOS loses the peer at credential lookup.
        // Only defer a watcher probe. Other clients may open storage on None.
        let watcher_probe = purpose == ConnectPurpose::WatcherIdentity;
        let stream = match tokio::time::timeout(IO_TIMEOUT, UnixStream::connect(path)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None);
            }
            Ok(Err(error)) if watcher_probe && error.kind() == io::ErrorKind::ConnectionReset => {
                return Ok(None);
            }
            _ => return Err(unavailable()),
        };
        let credentials = match stream.peer_cred() {
            Ok(credentials) => credentials,
            Err(error) if watcher_probe && error.kind() == io::ErrorKind::NotConnected => {
                return Ok(None);
            }
            Err(_) => return Err(unavailable()),
        };
        if credentials.uid() != uid {
            return Err("native project owner identity could not be verified".to_owned());
        }
        let peer = super::OwnerPeer {
            pid: credentials
                .pid()
                .and_then(|pid| u32::try_from(pid).ok())
                .and_then(std::num::NonZeroU32::new),
        };
        Ok(Some(Self {
            stream,
            project,
            peer,
        }))
    }

    pub(crate) async fn call_owned(
        self,
        call: ToolCall,
        context: ToolCallContext,
        expected_owner: Option<String>,
    ) -> Result<(String, ToolResult), ToolError> {
        self.call_forwarded(call, context, Forwarding::direct(expected_owner))
            .await
    }

    pub(crate) async fn call_forwarded(
        self,
        call: ToolCall,
        context: ToolCallContext,
        forwarding: Forwarding,
    ) -> Result<(String, ToolResult), ToolError> {
        let version = if call.name == super::VERSION_PROBE {
            PREVIOUS_PROTOCOL_VERSION
        } else {
            PROTOCOL_VERSION
        };
        self.exchange(call, context, forwarding, version)
            .await?
            .ok_or_else(owner_closed_without_reply)
    }

    pub(super) async fn plain_cli_status(
        self,
        root: &Path,
        context: ToolCallContext,
    ) -> Result<ToolResult, ToolError> {
        let peer = self.peer;
        let status = ToolCall {
            name: "codevetra_status".to_owned(),
            arguments: Map::new(),
        };
        if let Some((_, result)) = self
            .exchange(
                status.clone(),
                context.clone(),
                Forwarding::direct(None),
                PROTOCOL_VERSION,
            )
            .await?
        {
            return Ok(result);
        }
        // A v4 listener closes an incompatible request before dispatch. Only
        // the CLI's argument-free read can be repeated on the authenticated peer.
        if peer.pid().is_none() || context.should_stop() {
            return Err(owner_closed_without_reply());
        }
        let legacy = tokio::time::timeout_at(context.deadline(), Self::connect(root))
            .await
            .map_err(|_| owner_closed_without_reply())?
            .map_err(super::transport_error)?
            .filter(|client| client.peer == peer)
            .ok_or_else(owner_closed_without_reply)?;
        if context.should_stop() {
            return Err(owner_closed_without_reply());
        }
        legacy
            .exchange(
                status,
                context,
                Forwarding::direct(None),
                PREVIOUS_PROTOCOL_VERSION,
            )
            .await?
            .map(|(_, result)| result)
            .ok_or_else(owner_closed_without_reply)
    }

    async fn exchange(
        mut self,
        call: ToolCall,
        context: ToolCallContext,
        forwarding: Forwarding,
        version: u8,
    ) -> Result<Option<(String, ToolResult)>, ToolError> {
        let remaining = context
            .deadline()
            .saturating_duration_since(tokio::time::Instant::now());
        let timeout_millis = u32::try_from(
            remaining
                .min(Duration::from_millis(u64::from(MAXIMUM_REQUEST_MILLIS)))
                .as_millis(),
        )
        .map_err(|_| super::transport_error(unavailable()))?;
        if timeout_millis == 0 {
            return Err(super::transport_error(
                "native owner request deadline expired",
            ));
        }
        let request = Request {
            version,
            project: self.project,
            expected_owner: forwarding.expected_owner,
            macro_job_base: forwarding.macro_job_base,
            tool: call.name,
            arguments: call.arguments,
            // Protocol 4 needs a client-side reserve. Protocol 5 owners from
            // this release on reserve in Request::admit. Restart a v4.0.16
            // owner after upgrading because it uses the full wire timeout.
            timeout_millis: if version == PREVIOUS_PROTOCOL_VERSION {
                owner_work_millis(timeout_millis)
            } else {
                timeout_millis
            },
            tool_ceiling: context.tool_ceiling().map(<[String]>::to_vec),
            read_only: context.is_read_only(),
        };
        // Framing is bounded before admission. Once a complete request is sent,
        // a stop must notify the owner and retain its actual terminal reply.
        tokio::select! {
            biased;
            sent = tokio::time::timeout(IO_TIMEOUT, write_frame(&mut self.stream, &request, REQUEST_BYTES)) => {
                sent.map_err(|_| super::transport_error(unavailable()))?
                    .map_err(|error| {
                        if error == FRAME_LIMIT_EXCEEDED && request.arguments.contains_key("scope") {
                            crate::mcp_handler::worktree_scope::invalid("the combined request exceeds the 65536-byte owner frame")
                        } else { super::transport_error(error) }
                    })?;
            },
            () = context.cancellation().cancelled() => return Err(super::transport_error("native owner request was cancelled before admission; any transport outcome is unverified")),
            () = tokio::time::sleep_until(context.deadline()) => return Err(super::transport_error("native owner request deadline expired before admission; any transport outcome is unverified")),
        }
        let (mut reader, mut writer) = self.stream.into_split();
        let reply = read_optional_frame::<Reply>(&mut reader, RESPONSE_BYTES);
        tokio::pin!(reply);
        let reply = tokio::select! {
            biased;
            result = &mut reply => result,
            () = context.cancellation().cancelled() => {
                let _notified = tokio::time::timeout(IO_TIMEOUT, writer.shutdown()).await;
                reply.await
            },
            () = tokio::time::sleep_until(context.deadline()) => {
                let _notified = tokio::time::timeout(IO_TIMEOUT, writer.shutdown()).await;
                reply.await
            },
        }
        .map_err(super::transport_error)?;
        match reply {
            Some(Reply::Ok {
                owner_instance,
                result,
            }) => Ok(Some((owner_instance, result))),
            Some(Reply::Error(error)) => Err(error),
            None => Ok(None),
        }
    }
}

type Connection = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Lifetime follows the cache entry that owns this project's storage lease.
pub(crate) struct CachedOwner {
    stop: watch::Sender<bool>,
    sessions: fs::File,
    task: tokio::task::JoinHandle<Result<(), String>>,
}

impl CachedOwner {
    pub(crate) async fn start(
        root: &Path,
        handler: Arc<dyn ToolHandler>,
        watcher: crate::auto_sync::WatcherProbe,
        context: &ToolCallContext,
    ) -> Result<Self, String> {
        let sessions = session_directory(root).await?;
        let mut listener = OwnerListener::bind_for(root, context).await?;
        listener.watcher = watcher;
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(async move { listener.run(handler, stopped).await });
        Ok(Self {
            stop,
            sessions,
            task,
        })
    }

    pub(crate) fn reserve_eviction(&self) -> bool {
        self.sessions.try_lock().is_ok()
    }

    pub(crate) fn cancel_eviction(&self) -> Result<(), String> {
        self.sessions.unlock().map_err(|_| unavailable())
    }

    pub(crate) async fn close(self) -> Result<(), String> {
        self.stop.send_replace(true);
        self.task.await.map_err(|_| unavailable())?
    }
}

pub(crate) struct OwnerListener {
    pub(super) watcher: crate::auto_sync::WatcherProbe,
    listener: UnixListener,
    _guard: SocketGuard,
    project: String,
    uid: u32,
    instance: String,
    connections: FuturesUnordered<Connection>,
}

impl OwnerListener {
    /// Called only after this process has acquired the project's native primary.
    pub(crate) async fn bind(root: &Path) -> Result<Self, String> {
        Self::bind_for(root, &ToolCallContext::local(IO_TIMEOUT)).await
    }

    async fn bind_for(root: &Path, context: &ToolCallContext) -> Result<Self, String> {
        let root = root.to_owned();
        let (path, project, uid, previous) = tokio::task::spawn_blocking(move || {
            let (path, project, uid) = endpoint(&root)?;
            let previous = socket_identity(&path, uid)?;
            Ok::<_, String>((path, project, uid, previous))
        })
        .await
        .map_err(|_| unavailable())??;
        if context.should_stop() {
            return Err(unavailable());
        }
        if previous.is_some() {
            let probe = tokio::select! {
                biased;
                () = context.cancellation().cancelled() => return Err(unavailable()),
                () = tokio::time::sleep_until(context.deadline()) => return Err(unavailable()),
                result = tokio::time::timeout(IO_TIMEOUT, UnixStream::connect(&path)) => result,
            };
            match probe {
                Ok(Err(error))
                    if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                    ) => {}
                _ => {
                    return Err(
                        "another project owner endpoint is active or unavailable".to_owned()
                    );
                }
            }
        }
        let (socket, guard, instance) = tokio::task::spawn_blocking(move || {
            if let Some(previous) = previous {
                match socket_identity(&path, uid)? {
                    Some(current) if current == previous => {
                        fs::remove_file(&path).map_err(|_| unavailable())?;
                    }
                    None => {}
                    Some(_) => return Err(unavailable()),
                }
            }
            let mut random = [0_u8; OWNER_INSTANCE_BYTES];
            getrandom::fill(&mut random).map_err(|_| unavailable())?;
            let mut instance = String::with_capacity(OWNER_INSTANCE_BYTES * HEX_DIGITS_PER_BYTE);
            for byte in random {
                write!(&mut instance, "{byte:02x}").map_err(|_| unavailable())?;
            }
            let socket =
                std::os::unix::net::UnixListener::bind(&path).map_err(|_| unavailable())?;
            let metadata = fs::symlink_metadata(&path).map_err(|_| unavailable())?;
            let guard = SocketGuard {
                path,
                device: metadata.dev(),
                inode: metadata.ino(),
            };
            fs::set_permissions(&guard.path, fs::Permissions::from_mode(PRIVATE_SOCKET_MODE))
                .map_err(|_| unavailable())?;
            socket.set_nonblocking(true).map_err(|_| unavailable())?;
            Ok::<_, String>((socket, guard, instance))
        })
        .await
        .map_err(|_| unavailable())??;
        if context.should_stop() {
            return Err(unavailable());
        }
        let listener = UnixListener::from_std(socket).map_err(|_| unavailable())?;
        Ok(Self {
            listener,
            _guard: guard,
            watcher: crate::auto_sync::WatcherProbe::default(),
            project,
            uid,
            instance,
            connections: FuturesUnordered::new(),
        })
    }

    pub(crate) async fn run(
        &mut self,
        handler: Arc<dyn ToolHandler>,
        mut stop: watch::Receiver<bool>,
    ) -> Result<(), String> {
        let (closing, _) = watch::channel(false);
        let result = loop {
            tokio::select! {
                biased;
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() { break Ok(()); }
                }
                _ = self.connections.next(), if !self.connections.is_empty() => {},
                accepted = self.listener.accept(), if self.connections.len() < CONNECTIONS => {
                    let Ok((stream, _)) = accepted else { break Err(unavailable()) };
                    if stream.peer_cred().is_ok_and(|credentials| credentials.uid() == self.uid) {
                        let Ok(permit) = ADMISSION.try_acquire() else { continue };
                        let connection = OwnerConnection {
                            handler: handler.clone(),
                            project: self.project.clone(),
                            owner_instance: self.instance.clone(),
                            watcher: self.watcher.clone(),
                        };
                        let closing = closing.subscribe();
                        self.connections.push(Box::pin(async move {
                            let _permit = permit;
                            connection.serve(stream, closing).await;
                        }));
                    }
                }
            }
        };
        let _ = closing.send(true);
        // All request futures stay here until cancelled native work has been
        // acknowledged by the project owner. Nothing is spawned or detached.
        while self.connections.next().await.is_some() {}
        result
    }
}

struct SocketGuard {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|metadata| {
            metadata.file_type().is_socket()
                && metadata.dev() == self.device
                && metadata.ino() == self.inode
        }) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn socket_identity(path: &Path, uid: u32) -> Result<Option<(u64, u64)>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() && meta.uid() == uid => {
            Ok(Some((meta.dev(), meta.ino())))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        _ => Err("native project owner endpoint is unsafe".to_owned()),
    }
}

// Session presence uses an advisory lock on the existing state directory. The
// native storage lock is independent. No marker, heartbeat or extra socket is needed.
async fn session_directory(root: &Path) -> Result<fs::File, String> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        use rustix::fs::{CWD, Mode, OFlags, openat};
        let state = codevetra_config::project_state_directory(&root).map_err(|_| unavailable())?;
        let fd = fs::File::from(
            openat(
                CWD,
                state,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| unavailable())?,
        );
        if fd.metadata().map_err(|_| unavailable())?.uid() != rustix::process::geteuid().as_raw() {
            return Err(unavailable());
        }
        Ok(fd)
    })
    .await
    .map_err(|_| unavailable())?
}

pub(super) async fn existing_session(
    root: &Path,
    request: &super::StorageRequest,
) -> Result<Option<fs::File>, super::OwnerStartupError> {
    use super::OwnerStartupError;
    if super::OwnerClient::connect_for_startup(root, request)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let directory = session_directory(root)
        .await
        .map_err(OwnerStartupError::Probe)?;
    let deadline = tokio::time::Instant::now() + IO_TIMEOUT;
    loop {
        match directory.try_lock_shared() {
            Ok(()) => {
                return Ok(super::OwnerClient::connect_for_startup(root, request)
                    .await?
                    .map(|_| directory));
            }
            Err(fs::TryLockError::WouldBlock) if tokio::time::Instant::now() < deadline => {
                tokio::select! {
                    biased;
                    error = request.stopped() => return Err(OwnerStartupError::ProbeStopped(error)),
                    () = tokio::time::sleep(Duration::from_millis(25)) => {}
                }
            }
            Err(_) => {
                return Err(OwnerStartupError::Probe(
                    "project owner is parking; retry the MCP connection".to_owned(),
                ));
            }
        }
    }
}

async fn idle_project_sessions(
    handler: &crate::mcp_handler::RocksHandler,
    policy: &crate::watch_policy::WatchPolicy,
) -> Result<Vec<fs::File>, String> {
    'checking: loop {
        policy.idle().await?;
        let Some(since) = policy.idle_since() else {
            continue;
        };
        let mut fences = Vec::new();
        for root in handler.owned_projects().await {
            let directory = session_directory(&root).await?;
            match directory.try_lock() {
                Ok(()) => fences.push(directory),
                Err(fs::TryLockError::WouldBlock) => {
                    policy.touch();
                    continue 'checking;
                }
                Err(_) => return Err(unavailable()),
            }
        }
        if policy.idle_since() == Some(since) {
            return Ok(fences);
        }
    }
}

fn endpoint(root: &Path) -> Result<(PathBuf, String, u32), String> {
    endpoint_for_user(root, rustix::process::geteuid().as_raw())
}

fn endpoint_for_user(root: &Path, uid: u32) -> Result<(PathBuf, String, u32), String> {
    let root = fs::canonicalize(root).map_err(|_| unavailable())?;
    let state =
        codevetra_config::project_state_directory(&root).map_err(|error| error.to_string())?;
    match fs::symlink_metadata(&state) {
        Ok(metadata)
            if metadata.is_dir() && !metadata.file_type().is_symlink() && metadata.uid() == uid => {
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        _ => return Err("native project state is unsafe".to_owned()),
    }
    let mut hash = blake3::Hasher::new_derive_key("cartograph-native-owner-root-v1");
    hash.update(root.as_os_str().as_encoded_bytes());
    let project = hash.finalize().to_hex().to_string();
    let path = state.join("owner.sock");
    // macOS sockaddr_un has a 104-byte pathname; leave room for its NUL.
    let path = if path.as_os_str().as_encoded_bytes().len() < LOCAL_SOCKET_PATH_BYTES {
        path
    } else {
        let directory = PathBuf::from(format!("/tmp/codevetra-owner-{uid}"));
        match fs::DirBuilder::new()
            .mode(PRIVATE_DIRECTORY_MODE)
            .create(&directory)
        {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(unavailable()),
        }
        let metadata = fs::symlink_metadata(&directory).map_err(|_| unavailable())?;
        if !metadata.is_dir()
            || metadata.file_type().is_symlink()
            || metadata.uid() != uid
            || metadata.mode() & GROUP_AND_OTHER_PERMISSIONS != 0
        {
            return Err("native project owner directory is unsafe".to_owned());
        }
        directory.join(format!("{project}.sock"))
    };
    Ok((path, project, uid))
}

struct OwnerConnection {
    watcher: crate::auto_sync::WatcherProbe,
    handler: Arc<dyn ToolHandler>,
    project: String,
    owner_instance: String,
}

impl OwnerConnection {
    async fn serve(self, mut stream: UnixStream, mut closing: watch::Receiver<bool>) {
        let Self {
            handler,
            project,
            owner_instance,
            watcher,
        } = self;
        let request: Request =
            match tokio::time::timeout(IO_TIMEOUT, read_frame(&mut stream, REQUEST_BYTES)).await {
                Ok(Ok(request)) => request,
                _ => return,
            };
        if request.project != project
            || !(1..=MAXIMUM_REQUEST_MILLIS).contains(&request.timeout_millis)
        {
            return;
        }
        let changed = request
            .expected_owner
            .as_ref()
            .is_some_and(|expected| expected != &owner_instance);
        if let Some(error) = request.owner_error(changed) {
            Reply::Error(error).send(&mut stream).await;
            return;
        }
        if request.tool == super::VERSION_PROBE {
            if request.arguments.is_empty() && request.tool_ceiling.is_none() {
                let reply = Reply::Ok {
                    owner_instance,
                    result: ToolResult::text(env!("CARGO_PKG_VERSION")).with_structured_content(
                        Map::from_iter([
                            (
                                "generationDigestVersion".to_owned(),
                                Value::from(
                                    codevetra_domain::GenerationDigestVersion::CURRENT
                                        .database_value(),
                                ),
                            ),
                            ("watcher".to_owned(), serde_json::json!(watcher.activity())),
                        ]),
                    ),
                };
                reply.send(&mut stream).await;
            }
            return;
        }
        let Ok(scope) = NestedDispatch::new(&owner_instance, changed, request.macro_job_base)
        else {
            Reply::Error(ToolError::internal()).send(&mut stream).await;
            return;
        };
        let Some((call, context)) = request.admit(handler.as_ref()) else {
            Reply::Error(super::transport_error(
                "The owner rejected the tool or its authorization ceiling. Check the serving host's tool profile.",
            ))
            .send(&mut stream).await;
            return;
        };
        let scoped_listing = call.name == crate::mcp_handler::FILES_TOOL
            && ["scope", crate::mcp_handler::worktree_overlay::ARGUMENT]
                .iter()
                .any(|argument| call.arguments.contains_key(*argument));
        let operation = crate::mcp_handler::continuation::ISSUER
            .scope(scope, handler.call(call, context.clone()));
        tokio::pin!(operation);
        let mut unexpected = [0_u8; 1];
        let result = tokio::select! {
            result = &mut operation => result,
            _ = stream.read(&mut unexpected) => { context.cancellation().cancel(); operation.await },
            _ = closing.changed() => { context.cancellation().cancel(); operation.await },
            () = tokio::time::sleep_until(context.deadline()) => { context.cancellation().cancel(); operation.await },
        };
        // Older clients send their original pin even on fresh requests.
        let result = if changed {
            result.and_then(|result| crate::mcp_handler::continuation::present(result, 0, true))
        } else {
            result
        };
        let reply = match result {
            Ok(result) => Reply::Ok {
                owner_instance,
                result,
            },
            Err(error) => Reply::Error(error),
        };
        reply.send_result(&mut stream, scoped_listing).await;
    }
}

impl Request {
    fn owner_error(&self, changed: bool) -> Option<ToolError> {
        if self.version != PROTOCOL_VERSION
            && !(self.version == PREVIOUS_PROTOCOL_VERSION && self.tool == super::VERSION_PROBE)
        {
            return Some(super::transport_error(
                "native owner protocol versions are incompatible. Reconnect with matching owner and client binaries.",
            ));
        }
        if changed {
            return crate::mcp_handler::continuation::owner_conflict(&self.tool, &self.arguments);
        }
        None
    }
    fn admit(self, handler: &dyn ToolHandler) -> Option<(ToolCall, ToolCallContext)> {
        if !handler.tools().iter().any(|tool| tool.name() == self.tool) {
            return None;
        }
        let work_millis = owner_work_millis(self.timeout_millis);
        let context = ToolCallContext::local(Duration::from_millis(u64::from(work_millis)));
        let context = if let Some(ceiling) = self.tool_ceiling {
            context
                .with_tool_ceiling(ceiling.iter().map(String::as_str))
                .ok()?
        } else {
            context
        };
        let context = if self.read_only {
            context.with_read_only()
        } else {
            context
        };
        if !context.allows_tool(&self.tool) {
            return None;
        }
        Some((
            ToolCall {
                name: self.tool,
                arguments: self.arguments,
            },
            context,
        ))
    }
}

async fn read_frame<T: serde::de::DeserializeOwned>(
    input: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> Result<T, String> {
    read_optional_frame(input, limit)
        .await?
        .ok_or_else(unavailable)
}

async fn read_optional_frame<T: serde::de::DeserializeOwned>(
    input: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> Result<Option<T>, String> {
    let mut header = [0; 4];
    let received = input.read(&mut header).await.map_err(|_| unavailable())?;
    if received == 0 {
        return Ok(None);
    }
    input
        .read_exact(&mut header[received..])
        .await
        .map_err(|_| unavailable())?;
    let length = usize::try_from(u32::from_be_bytes(header)).map_err(|_| unavailable())?;
    if length == 0 || length > limit {
        return Err(FRAME_LIMIT_EXCEEDED.to_owned());
    }
    let mut bytes = vec![0; length];
    input
        .read_exact(&mut bytes)
        .await
        .map_err(|_| unavailable())?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| "native owner frame is invalid".to_owned())
}

fn owner_closed_without_reply() -> ToolError {
    super::transport_error(
        "native project owner closed without a frame. Verify that owner and client use compatible binaries.",
    )
}

async fn write_frame<T: Serialize>(
    output: &mut (impl AsyncWrite + Unpin),
    value: &T,
    limit: usize,
) -> Result<(), String> {
    let bytes = codevetra_mcp::encode_bounded_json(value, limit)
        .map_err(|_| unavailable())?
        .ok_or_else(|| FRAME_LIMIT_EXCEEDED.to_owned())?;
    write_bytes(output, &bytes).await
}

async fn write_bytes(output: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> Result<(), String> {
    output
        .write_u32(u32::try_from(bytes.len()).map_err(|_| unavailable())?)
        .await
        .map_err(|_| unavailable())?;
    output.write_all(bytes).await.map_err(|_| unavailable())
}

fn unavailable() -> String {
    "native project owner transport is unavailable".to_owned()
}

/// Run the headless Unix owner until its listener finishes or shutdown is requested.
pub(super) async fn watch(
    root: &Path,
    handler: Arc<crate::mcp_handler::RocksHandler>,
    mut shutdown: super::Shutdown,
    policy: &crate::watch_policy::WatchPolicy,
) -> Result<Vec<fs::File>, String> {
    let mut listener = OwnerListener::bind(root).await?;
    listener.watcher = handler.watcher_probe().await;
    handler.enable_secondary_owners();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let owner = listener.run(handler.project_socket(), stopped);
    policy.touch();
    policy.record("ready", None).await;
    if !policy.managed_log() {
        std::io::Write::write_all(
            &mut std::io::stdout().lock(),
            b"{\"owner\":\"ready\",\"autoSync\":true}\n",
        )
        .map_err(|_| "headless owner readiness output failed".to_owned())?;
    }
    tokio::pin!(owner);
    let reason = tokio::select! {
        biased;
        result = &mut owner => return result.map(|()| Vec::new()),
        _ = shutdown.requested() => Ok(("shutdown", Vec::new())),
        idle = idle_project_sessions(&handler, policy) => idle.map(|fences| ("idle_exit", fences)),
    };
    stop.send_replace(true);
    owner.await?;
    let (event, fences) = reason?;
    policy.record(event, None).await;
    Ok(fences)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_handler::RocksHandler;
    use codevetra_agent::RocksProjectRuntime;
    use codevetra_db::rocks::StorageRequest;
    use serde_json::json;

    fn admitted_scan(timeout_millis: u32) -> Result<ToolCallContext, Box<dyn std::error::Error>> {
        let tools = RocksHandler::definitions(false)?;
        let handler = super::super::OwnerProxy::new(Path::new("example"), tools, false);
        let request = Request {
            version: PROTOCOL_VERSION,
            project: "example".to_owned(),
            expected_owner: None,
            macro_job_base: None,
            tool: "codevetra_find".to_owned(),
            arguments: serde_json::from_value(json!({"by":"content", "query":"example"}))?,
            timeout_millis,
            tool_ceiling: None,
            read_only: false,
        };
        let (_, context) = request.admit(&handler).ok_or("scan rejected")?;
        Ok(context)
    }

    #[tokio::test(start_paused = true)]
    async fn queued_scan_reports_busy_before_client_half_close_after_transit()
    -> Result<(), Box<dyn std::error::Error>> {
        let budget = crate::owner_memory::Budget::default();
        let client = ToolCallContext::local(Duration::from_millis(500));
        let _held = budget.read(&client).await?;
        // The wire timeout was sampled before the request reached the owner.
        tokio::time::advance(Duration::from_millis(10)).await;
        let owner = admitted_scan(500)?;
        let read = budget.read(&owner);
        tokio::pin!(read);
        let result = tokio::select! {
            result = &mut read => result,
            () = tokio::time::sleep_until(client.deadline()) => {
                owner.cancellation().cancel();
                read.await
            }
        };
        let error = result.err().ok_or("scan unexpectedly admitted")?;
        let diagnostic = error.diagnostic().ok_or("missing retry guidance")?;
        assert_eq!(diagnostic.code, "owner_busy");
        assert!(diagnostic.retryable);
        assert_eq!(diagnostic.next_action, "Retry after 1 second.");
        assert!(tokio::time::Instant::now() < client.deadline());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn owner_keeps_at_least_half_of_even_the_shortest_request_budget()
    -> Result<(), Box<dyn std::error::Error>> {
        for (sent, work) in [(1, 1), (2, 1), (9, 5), (500, 475), (60_000, 59_975)] {
            let now = tokio::time::Instant::now();
            let owner = admitted_scan(sent)?;
            assert_eq!(owner.deadline() - now, Duration::from_millis(work));
        }
        Ok(())
    }

    #[tokio::test]
    async fn status_reserves_reply_time_on_the_wire_only_for_the_previous_protocol()
    -> Result<(), Box<dyn std::error::Error>> {
        // The CLI budget exceeds the wire cap, so these values are independent of wall time.
        for (version, sent) in [
            (PROTOCOL_VERSION, 300_000),
            (PREVIOUS_PROTOCOL_VERSION, 299_975),
        ] {
            let (stream, mut peer) = UnixStream::pair()?;
            let client = OwnerClient {
                stream,
                project: "example".to_owned(),
                peer: super::super::OwnerPeer { pid: None },
            };
            let status = ToolCall {
                name: "codevetra_status".to_owned(),
                arguments: Map::new(),
            };
            let calling = client.exchange(
                status,
                ToolCallContext::local(Duration::from_mins(10)),
                Forwarding::direct(None),
                version,
            );
            let receive = async move { read_frame::<Request>(&mut peer, REQUEST_BYTES).await };
            let (request, reply) =
                tokio::time::timeout(IO_TIMEOUT, async { tokio::join!(receive, calling) }).await?;
            assert_eq!(request?.timeout_millis, sent);
            assert!(reply?.is_none());
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn waiting_index_switches_to_ipc_when_the_primary_finishes_binding()
    -> Result<(), Box<dyn std::error::Error>> {
        let project = tempfile::tempdir()?;
        let root = project.path();
        let native =
            RocksProjectRuntime::open(root, &StorageRequest::new(Duration::from_secs(10))?).await?;
        let opening = crate::connect_index_runtime(root);
        tokio::pin!(opening);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut opening)
                .await
                .is_err()
        );
        let listener = OwnerListener::bind(root).await?;
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(3), opening).await?,
            Ok(crate::IndexTarget::Owner)
        ));
        drop(listener);
        native.shutdown().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refused_secondary_listener_drains_the_new_native_lease()
    -> Result<(), Box<dyn std::error::Error>> {
        let primary = tempfile::tempdir()?;
        let secondary = tempfile::tempdir()?;
        let request = StorageRequest::new(Duration::from_secs(30))?;
        let runtime = RocksProjectRuntime::open(secondary.path(), &request).await?;
        let occupied_socket = OwnerListener::bind(secondary.path()).await?;
        runtime.shutdown().await?;
        let primary_runtime = RocksProjectRuntime::open(primary.path(), &request).await?;
        let handler = Arc::new(RocksHandler::new(primary_runtime, false)?);
        handler.enable_secondary_owners();
        let call = ToolCall {
            name: "codevetra_status".to_owned(),
            arguments: serde_json::from_value(json!({"projectPath":secondary.path()}))?,
        };
        assert!(
            handler
                .call(call, ToolCallContext::local(Duration::from_secs(10)))
                .await
                .is_err()
        );
        let reopened = RocksProjectRuntime::open(secondary.path(), &request).await?;
        reopened.shutdown().await?;
        drop(occupied_socket);
        handler.close().await?;
        Ok(())
    }

    enum StatusReply {
        Running,
        FailImmediately,
        FailAtDeadline(ToolErrorCode),
    }

    struct RetainedJobHandler {
        definition: codevetra_mcp::ToolDefinition,
        actions: std::sync::Mutex<Vec<String>>,
        status_reply: StatusReply,
    }

    fn retained_job_handler(
        status_reply: StatusReply,
    ) -> Result<Arc<RetainedJobHandler>, Box<dyn std::error::Error>> {
        Ok(Arc::new(RetainedJobHandler {
            definition: RocksHandler::definitions(false)?
                .into_iter()
                .find(|definition| definition.name() == "codevetra_admin")
                .ok_or("admin missing")?,
            actions: std::sync::Mutex::new(Vec::new()),
            status_reply,
        }))
    }

    impl ToolHandler for RetainedJobHandler {
        fn tools(&self) -> Vec<codevetra_mcp::ToolDefinition> {
            vec![self.definition.clone()]
        }
        fn call(
            &self,
            call: ToolCall,
            context: ToolCallContext,
        ) -> codevetra_mcp::BoxToolFuture<'_> {
            Box::pin(async move {
                let action = call
                    .arguments
                    .get("action")
                    .and_then(Value::as_str)
                    .ok_or_else(ToolError::internal)?;
                self.actions
                    .lock()
                    .map_err(|_| ToolError::internal())?
                    .push(action.to_owned());
                if action == "oversized" {
                    return Ok(ToolResult::text("x".repeat(RESPONSE_BYTES)));
                }
                if action == "status" {
                    match self.status_reply {
                        StatusReply::Running => {}
                        StatusReply::FailImmediately => {
                            return Err(super::super::transport_error("status unavailable"));
                        }
                        StatusReply::FailAtDeadline(code) => {
                            tokio::time::sleep_until(context.deadline()).await;
                            return Err(crate::mcp_handler::safe_error(code, "status expired"));
                        }
                    }
                }
                let status = if action == "cancel" {
                    "cancelled"
                } else {
                    "running"
                };
                let report = json!({"jobId":7, "status":status});
                Ok(
                    ToolResult::text(report.to_string()).with_structured_content(
                        report
                            .as_object()
                            .cloned()
                            .ok_or_else(ToolError::internal)?,
                    ),
                )
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn oversized_owner_reply_reports_output_limit_without_losing_transport()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        fs::DirBuilder::new()
            .mode(PRIVATE_DIRECTORY_MODE)
            .create(root.path().join(".codevetra"))?;
        let handler = retained_job_handler(StatusReply::Running)?;
        let mut listener = OwnerListener::bind(root.path()).await?;
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(async move { listener.run(handler, stopped).await });
        let result = admin(root.path(), "oversized", None, None).await;
        assert!(
            matches!(result, Err(error) if error.wire_message().starts_with("native_owner_output_too_large:"))
        );
        let (_, result) = admin(root.path(), "status", None, None).await?;
        assert_eq!(
            result.structured_content().ok_or("status missing")?["status"],
            "running"
        );
        stop.send(true)?;
        tokio::time::timeout(Duration::from_secs(3), task).await???;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn expiring_status_observer_never_polls_or_cancels_retained_job()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        fs::DirBuilder::new()
            .mode(PRIVATE_DIRECTORY_MODE)
            .create(root.path().join(".codevetra"))?;
        let handler = retained_job_handler(StatusReply::Running)?;
        let mut listener = OwnerListener::bind(root.path()).await?;
        let (stop, stopped) = watch::channel(false);
        let serving = handler.clone();
        let task = tokio::spawn(async move { listener.run(serving, stopped).await });
        let context = ToolCallContext::local(Duration::from_secs(1));
        let observer = context.clone();
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            crate::rocks_cli::remote_job::RemoteJobs::new(root.path()).run(
                ToolCall {
                    name: "codevetra_admin".to_owned(),
                    arguments: serde_json::from_value(json!({"action":"status", "jobId":7}))?,
                },
                context,
                |_| {},
            ),
        )
        .await??;
        let report = result.structured_content().ok_or("status missing")?;
        assert_eq!(report["status"], "running");
        tokio::time::sleep_until(observer.deadline()).await;
        observer.cancellation().cancel();
        let observed_actions = handler
            .actions
            .lock()
            .map_err(|_| "actions poisoned")?
            .clone();
        stop.send(true)?;
        tokio::time::timeout(Duration::from_secs(3), task).await???;
        assert_eq!(observed_actions, ["status"]);
        Ok(())
    }

    #[tokio::test]
    async fn failed_status_poll_cancels_the_job_only_near_the_client_deadline()
    -> Result<(), Box<dyn std::error::Error>> {
        for reply in [
            StatusReply::FailImmediately,
            StatusReply::FailAtDeadline(ToolErrorCode::Unavailable),
            StatusReply::FailAtDeadline(ToolErrorCode::Timeout),
        ] {
            let root = tempfile::tempdir()?;
            fs::DirBuilder::new()
                .mode(PRIVATE_DIRECTORY_MODE)
                .create(root.path().join(".codevetra"))?;
            let handler = retained_job_handler(reply)?;
            let mut listener = OwnerListener::bind(root.path()).await?;
            let (stop, stopped) = watch::channel(false);
            let call = ToolCall {
                name: "codevetra_admin".to_owned(),
                arguments: serde_json::from_value(json!({"action":"index"}))?,
            };
            let client = async {
                let context = ToolCallContext::local(Duration::from_millis(500));
                let result = crate::rocks_cli::remote_job::RemoteJobs::new(root.path())
                    .run(call, context, |_| {})
                    .await;
                stop.send_replace(true);
                result
            };
            let (served, result) = tokio::time::timeout(IO_TIMEOUT, async {
                tokio::join!(listener.run(handler.clone(), stopped), client)
            })
            .await?;
            served?;
            let actions = handler.actions.lock().map_err(|_| "actions poisoned")?;
            if matches!(handler.status_reply, StatusReply::FailImmediately) {
                assert_eq!(actions.as_slice(), ["index", "status"]);
                assert_eq!(result.err().as_deref(), Some("status unavailable"));
            } else {
                assert_eq!(actions.as_slice(), ["index", "status", "cancel"]);
                let report = result?;
                let data = report.structured_content().ok_or("missing job report")?;
                assert_eq!(data["jobId"], 7);
                assert_eq!(data["status"], "cancelled");
            }
        }
        Ok(())
    }

    #[test]
    fn endpoint_refuses_a_state_directory_owned_by_a_different_user()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let state = root.path().join(".codevetra");
        fs::create_dir(&state)?;
        fs::write(state.join("preserve"), b"existing private state")?;
        let before = fs::metadata(&state)?;
        let other_uid = before.uid().checked_add(1).ok_or("uid overflow")?;
        assert_eq!(
            endpoint_for_user(root.path(), other_uid),
            Err("native project state is unsafe".to_owned())
        );
        assert_eq!(fs::metadata(&state)?.mode(), before.mode());
        assert_eq!(fs::read(state.join("preserve"))?, b"existing private state");
        assert_eq!(
            endpoint(root.path())?.2,
            rustix::process::geteuid().as_raw()
        );
        Ok(())
    }

    struct NativeReadHandler {
        store: codevetra_db::rocks::AsyncProjectStore,
        definition: codevetra_mcp::ToolDefinition,
        gate: std::sync::Mutex<
            Option<(
                tokio::sync::oneshot::Sender<()>,
                std::sync::mpsc::Receiver<()>,
            )>,
        >,
    }

    impl ToolHandler for NativeReadHandler {
        fn tools(&self) -> Vec<codevetra_mcp::ToolDefinition> {
            vec![self.definition.clone()]
        }
        fn drain_cancelled_calls(&self) -> bool {
            true
        }
        fn call(&self, _: ToolCall, context: ToolCallContext) -> codevetra_mcp::BoxToolFuture<'_> {
            Box::pin(async move {
                let (entered, release) = self
                    .gate
                    .lock()
                    .map_err(|_| ToolError::internal())?
                    .take()
                    .ok_or_else(ToolError::internal)?;
                let request = StorageRequest::new(Duration::from_secs(30))
                    .map_err(|_| ToolError::internal())?;
                let budget =
                    codevetra_db::rocks::ReadBudget::new(100, 1_048_576, Duration::from_secs(30))
                        .map_err(|_| ToolError::internal())?;
                let operation = self.store.with_request(&request).state(
                    codevetra_db::rocks::StateAccess::read_only(None),
                    budget,
                    move |_, budget| {
                        let _entered = entered.send(());
                        release
                            .recv_timeout(Duration::from_secs(10))
                            .map_err(|_| codevetra_db::rocks::RocksError::Cancelled)?;
                        budget.checkpoint()?;
                        Ok(())
                    },
                );
                tokio::pin!(operation);
                let result = tokio::select! {
                    result = &mut operation => result,
                    () = context.cancellation().cancelled() => { request.cancel(); operation.await },
                };
                result.map_err(|_| {
                    super::super::transport_error(
                        "native read was cancelled after its worker drained",
                    )
                })?;
                Ok(ToolResult::text("native read finished"))
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_owner_client_half_closes_and_retains_the_real_native_completion()
    -> Result<(), Box<dyn std::error::Error>> {
        use codevetra_db::rocks::{AsyncProjectStore, StorageRuntime, StorePolicy, WorkerPolicy};
        let root = tempfile::tempdir()?;
        let directory = root.path().join(".codevetra/data");
        std::fs::create_dir_all(&directory)?;
        let runtime = StorageRuntime::new(WorkerPolicy::default())?;
        let store = AsyncProjectStore::open(
            &runtime,
            codevetra_db::rocks::ProjectOpening::new(
                directory,
                codevetra_domain::ContentDigest::from_bytes([42; 32]),
                StorePolicy::default(),
            ),
            &StorageRequest::new(Duration::from_secs(30))?,
        )
        .await?;
        let definition = RocksHandler::definitions(false)?
            .into_iter()
            .find(|definition| definition.name() == "codevetra_playbook")
            .ok_or("playbook missing")?;
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let handler = Arc::new(NativeReadHandler {
            store,
            definition,
            gate: std::sync::Mutex::new(Some((entered, released))),
        });
        let mut listener = OwnerListener::bind(root.path()).await?;
        let (stop, stopped) = watch::channel(false);
        let serving = tokio::spawn(async move { listener.run(handler, stopped).await });
        let client = OwnerClient::connect(root.path())
            .await?
            .ok_or("owner missing")?;
        let context = ToolCallContext::local(Duration::from_secs(30));
        let control = context.clone();
        let calling = tokio::spawn(async move {
            client
                .call_owned(
                    ToolCall {
                        name: "codevetra_playbook".to_owned(),
                        arguments: Map::new(),
                    },
                    context,
                    None,
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(3), started).await??;
        control.cancellation().cancel();
        tokio::time::sleep(Duration::from_millis(25)).await;
        let returned_early = calling.is_finished();
        release.send(())?;
        let actual = tokio::time::timeout(Duration::from_secs(3), calling).await??;
        assert!(
            !returned_early,
            "client returned while its native worker still ran"
        );
        assert!(
            actual.is_err_and(|error| error.wire_message().contains("after its worker drained"))
        );
        stop.send(true)?;
        tokio::time::timeout(Duration::from_secs(3), serving).await???;
        runtime
            .shutdown(&StorageRequest::new(Duration::from_secs(30))?)
            .await?;
        Ok(())
    }

    async fn start_owner(
        root: &Path,
    ) -> Result<
        (
            Arc<RocksHandler>,
            watch::Sender<bool>,
            tokio::task::JoinHandle<Result<(), String>>,
        ),
        Box<dyn std::error::Error>,
    > {
        let runtime =
            RocksProjectRuntime::open(root, &StorageRequest::new(Duration::from_secs(30))?).await?;
        let handler = Arc::new(RocksHandler::new(runtime, false)?);
        let mut listener = OwnerListener::bind(root).await?;
        let (stop, stopped) = watch::channel(false);
        let serving = handler.clone();
        let task = tokio::spawn(async move { listener.run(serving, stopped).await });
        Ok((handler, stop, task))
    }

    #[tokio::test]
    async fn previous_owner_protocol_can_probe_identity_but_cannot_dispatch_tools()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let (handler, stop, task) = start_owner(root.path()).await?;
        let (socket, project, _) = endpoint(root.path())?;
        for tool in [super::super::VERSION_PROBE, "codevetra_status"] {
            let mut stream = UnixStream::connect(&socket).await?;
            let request = json!({"version":4, "project":project, "expected_owner":null,
                "tool":tool, "arguments":{}, "timeout_millis":5_000, "tool_ceiling":null});
            write_frame(&mut stream, &request, REQUEST_BYTES).await?;
            let reply: Value =
                tokio::time::timeout(IO_TIMEOUT, read_frame(&mut stream, RESPONSE_BYTES)).await??;
            if tool == super::super::VERSION_PROBE {
                assert_eq!(
                    reply["result"]["content"][0]["text"],
                    env!("CARGO_PKG_VERSION")
                );
            } else {
                assert_eq!(reply["status"], "error", "{reply}");
                assert_eq!(reply["code"], "unavailable");
                assert!(
                    reply["message"]
                        .as_str()
                        .is_some_and(|text| text.contains("incompatible"))
                );
                // A v4 peer rejects any extra error fields.
                assert_eq!(reply.as_object().ok_or("missing error")?.len(), 3);
            }
        }
        stop.send(true)?;
        tokio::time::timeout(IO_TIMEOUT, task).await???;
        handler.close().await?;
        Ok(())
    }

    #[test]
    fn owner_errors_reject_unknown_fields_and_unredacted_internal_messages() {
        let diagnostic = json!({"code":"example","stage":"lookup","cause":"timeout",
            "retryable":true,"nextAction":"Try again"});
        let error = json!({"status":"error","code":"unavailable","message":"Lookup failed","diagnostic":diagnostic});
        assert!(serde_json::from_value::<Reply>(error.clone()).is_ok());
        let mut extra = error.clone();
        extra["diagnostic"]["extra"] = json!(true);
        assert!(serde_json::from_value::<Reply>(extra).is_err());
        let mut extra = error;
        extra["extra"] = json!(true);
        assert!(serde_json::from_value::<Reply>(extra).is_err());
        for invalid in [
            json!({"status":"error","code":"tool_failed","message":"unreviewed detail"}),
            json!({"status":"error","code":"unavailable","message":"x".repeat(ToolError::MAXIMUM_SAFE_MESSAGE_BYTES + 1)}),
        ] {
            assert!(serde_json::from_value::<Reply>(invalid).is_err());
        }
    }

    #[tokio::test]
    async fn only_eof_before_the_reply_header_allows_a_legacy_status_read()
    -> Result<(), Box<dyn std::error::Error>> {
        assert!(
            read_optional_frame::<Reply>(&mut &[][..], RESPONSE_BYTES)
                .await?
                .is_none()
        );
        for mut incomplete in [&[0][..], &[0, 0, 0][..], &[0, 0, 0, 1][..]] {
            assert!(
                read_optional_frame::<Reply>(&mut incomplete, RESPONSE_BYTES)
                    .await
                    .is_err()
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn current_client_identifies_a_v4_owner_and_reports_incompatible_tool_calls()
    -> Result<(), Box<dyn std::error::Error>> {
        for tool in [super::super::VERSION_PROBE, "codevetra_status"] {
            let (stream, mut legacy) = UnixStream::pair()?;
            let client = OwnerClient {
                stream,
                project: "example".to_owned(),
                peer: super::super::OwnerPeer { pid: None },
            };
            let serving = async move {
                let request: Request = read_frame(&mut legacy, REQUEST_BYTES).await?;
                // The released v4 listener closes a mismatched request without a reply.
                if request.version == 4 {
                    let reply = json!({"status":"ok", "owner_instance":"example",
                        "result":{"content":[{"type":"text","text":"4.0.15"}]}});
                    write_frame(&mut legacy, &reply, RESPONSE_BYTES).await?;
                }
                Ok::<_, String>(())
            };
            let calling = client.call_owned(
                ToolCall {
                    name: tool.to_owned(),
                    arguments: Map::new(),
                },
                ToolCallContext::local(IO_TIMEOUT),
                None,
            );
            let (served, reply) =
                tokio::time::timeout(IO_TIMEOUT, async { tokio::join!(serving, calling) }).await?;
            served?;
            if tool == super::super::VERSION_PROBE {
                assert_eq!(reply?.1.primary_text(), Some("4.0.15"));
            } else {
                assert!(
                    reply.is_err_and(|error| error.code() == ToolErrorCode::Unavailable
                        && error.wire_message().contains("compatible binaries"))
                );
            }
        }
        Ok(())
    }

    async fn admin(
        root: &Path,
        action: &str,
        job: Option<u64>,
        expected_owner: Option<String>,
    ) -> Result<(String, ToolResult), ToolError> {
        let mut arguments = Map::from_iter([("action".to_owned(), json!(action))]);
        if let Some(job) = job {
            arguments.insert("jobId".to_owned(), json!(job));
        }
        OwnerClient::connect(root)
            .await
            .map_err(super::super::transport_error)?
            .ok_or_else(|| super::super::transport_error("owner missing"))?
            .call_owned(
                ToolCall {
                    name: "codevetra_admin".to_owned(),
                    arguments,
                },
                ToolCallContext::local(Duration::from_secs(10)),
                expected_owner,
            )
            .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restarted_owner_rejects_old_job_polling_and_cancellation_before_dispatch()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let (handler, stop, task) = start_owner(root.path()).await?;
        let (first, started) = admin(root.path(), "embed", None, None).await?;
        assert_eq!(
            started.structured_content().ok_or("job missing")?["jobId"],
            1
        );
        stop.send(true)?;
        tokio::time::timeout(Duration::from_secs(5), task).await???;
        handler.close().await?;
        let (handler, stop, task) = start_owner(root.path()).await?;
        let (second, started) = admin(root.path(), "embed", None, None).await?;
        assert_ne!(first, second);
        assert_eq!(
            started.structured_content().ok_or("job missing")?["jobId"],
            1
        );
        for action in ["status", "cancel"] {
            let stale = admin(root.path(), action, Some(1), Some(first.clone())).await;
            assert!(matches!(stale, Err(error) if error.code() == ToolErrorCode::Conflict));
        }
        let (_, status) = OwnerClient::connect(root.path())
            .await?
            .ok_or("missing owner")?
            .call_owned(
                ToolCall {
                    name: "codevetra_status".to_owned(),
                    arguments: Map::new(),
                },
                ToolCallContext::local(IO_TIMEOUT),
                Some(first),
            )
            .await?;
        assert_eq!(
            serde_json::to_value(status)?["_meta"]["ownerChanged"],
            "true"
        );
        let (_, current) = admin(root.path(), "status", Some(1), Some(second)).await?;
        assert_eq!(
            current.structured_content().ok_or("job missing")?["jobId"],
            1
        );
        stop.send(true)?;
        tokio::time::timeout(Duration::from_secs(5), task).await???;
        handler.close().await?;
        Ok(())
    }
}
