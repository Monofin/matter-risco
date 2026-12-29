//! Bounded HAP IP server with plaintext pairing and encrypted control sessions.

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use httparse::Status;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, Mutex, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{timeout, Instant};

use crate::bridge::{event_value, HapBridge};
use crate::crypto::{RecordLayer, RECORD_TAG_BYTES};
use crate::error::HapError;
use crate::mdns::{HapServiceRecord, MdnsAdvertiser};
use crate::pair_setup::PairSetup;
use crate::pair_verify::PairVerify;
use crate::pairing::{ControllerPairing, PairingStore};
use crate::protocol::{
    encode_items, error_response as tlv_error_response, Tlv8, TLV_ERROR_AUTHENTICATION,
    TLV_ERROR_MAX_PEERS, TLV_ERROR_UNKNOWN, TLV_IDENTIFIER, TLV_METHOD, TLV_PERMISSIONS,
    TLV_PUBLIC_KEY, TLV_SEPARATOR, TLV_STATE,
};
use crate::session::Session;

const HAP_JSON: &str = "application/hap+json";
const HAP_TLV: &str = "application/pairing+tlv8";

/// Resource bounds for the HAP listener.
#[derive(Debug, Clone)]
pub struct HapServerConfig {
    pub bind_addr: SocketAddr,
    pub max_connections: usize,
    pub max_header_bytes: usize,
    pub max_body_bytes: usize,
    pub request_timeout: Duration,
    pub shutdown_timeout: Duration,
    /// Local addresses that must not serve HAP, such as a private link to another
    /// device. Connections that arrive on one are closed before any byte is read.
    pub refuse_local: Vec<IpAddr>,
}

impl Default for HapServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::from(([0, 0, 0, 0], 51826)),
            max_connections: 32,
            max_header_bytes: 16 * 1024,
            max_body_bytes: 64 * 1024,
            request_timeout: Duration::from_secs(10),
            shutdown_timeout: Duration::from_secs(5),
            refuse_local: Vec::new(),
        }
    }
}

impl HapServerConfig {
    fn validate(&self) -> Result<(), HapError> {
        if self.max_connections == 0
            || self.max_header_bytes < 512
            || self.max_body_bytes == 0
            || self.request_timeout.is_zero()
            || self.shutdown_timeout.is_zero()
        {
            return Err(HapError::Server(
                "invalid zero or undersized server limit".into(),
            ));
        }
        Ok(())
    }
}

/// Running server handle. Dropping it aborts the listener; [`shutdown`] also
/// retracts mDNS and waits for connection tasks within the configured bound.
pub struct HapServerHandle {
    local_addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<Result<(), HapError>>>,
    shutdown_timeout: Duration,
    advertiser: Arc<dyn MdnsAdvertiser>,
}

impl HapServerHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Resolve once the server can no longer be discovered; see [`MdnsAdvertiser::stopped`].
    pub async fn advertiser_stopped(&self) {
        self.advertiser.stopped().await
    }

    pub async fn shutdown(mut self) -> Result<(), HapError> {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        let Some(mut task) = self.task.take() else {
            return Ok(());
        };
        match timeout(self.shutdown_timeout, &mut task).await {
            Ok(result) => {
                result.map_err(|error| HapError::Server(format!("server task failed: {error}")))?
            }
            Err(_) => {
                task.abort();
                let _ = task.await;
                Err(HapError::Server(
                    "server shutdown timed out; task aborted".into(),
                ))
            }
        }
    }
}

impl Drop for HapServerHandle {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

/// Start the bounded listener and advertise the actual bound port.
pub async fn start_server(
    config: HapServerConfig,
    bridge: HapBridge,
    pairings: Arc<PairingStore>,
    advertiser: Arc<dyn MdnsAdvertiser>,
) -> Result<HapServerHandle, HapError> {
    config.validate()?;
    let listener = TcpListener::bind(config.bind_addr)
        .await
        .map_err(|error| HapError::Server(format!("bind {}: {error}", config.bind_addr)))?;
    let local_addr = listener
        .local_addr()
        .map_err(|error| HapError::Server(format!("read local address: {error}")))?;

    let mut record = bridge.service_record.clone();
    record.port = local_addr.port();
    let persisted_id = pairings.accessory_id()?;
    if !record.device_id.eq_ignore_ascii_case(&persisted_id) {
        return Err(HapError::Server(format!(
            "mDNS device ID {} does not match persisted accessory identity {persisted_id}",
            record.device_id
        )));
    }
    record.paired = pairings.is_paired()?;
    advertiser.advertise(&record).await?;
    let discovery = Arc::new(DiscoveryState {
        advertiser: advertiser.clone(),
        record: Mutex::new(record),
    });

    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task_config = config.clone();
    let task = tokio::spawn(run_listener(
        listener,
        task_config,
        bridge,
        pairings,
        discovery,
        shutdown_rx,
    ));
    Ok(HapServerHandle {
        local_addr,
        shutdown: Some(shutdown_tx),
        task: Some(task),
        // The listener owns the configured drain window; the handle allows a
        // small scheduling/retraction margin before enforcing its outer abort.
        shutdown_timeout: config
            .shutdown_timeout
            .saturating_add(Duration::from_secs(1)),
        advertiser,
    })
}

async fn run_listener(
    listener: TcpListener,
    config: HapServerConfig,
    bridge: HapBridge,
    pairings: Arc<PairingStore>,
    discovery: Arc<DiscoveryState>,
    mut shutdown: oneshot::Receiver<()>,
) -> Result<(), HapError> {
    let permits = Arc::new(Semaphore::new(config.max_connections));
    let mut connections = JoinSet::new();

    loop {
        let permit = tokio::select! {
            _ = &mut shutdown => break,
            permit = permits.clone().acquire_owned() => {
                permit.map_err(|_| HapError::Server("connection semaphore closed".into()))?
            }
        };
        let accepted = tokio::select! {
            _ = &mut shutdown => {
                drop(permit);
                break;
            }
            accepted = listener.accept() => accepted
        };
        match accepted {
            Ok((stream, _)) if refused(&config.refuse_local, &stream) => {
                drop(stream);
                drop(permit);
            }
            Ok((stream, peer)) => {
                let bridge = bridge.clone();
                let pairings = pairings.clone();
                let discovery = discovery.clone();
                let limits = config.clone();
                connections.spawn(async move {
                    let _permit = permit;
                    if let Err(error) =
                        serve_connection(stream, peer, limits, bridge, pairings, discovery).await
                    {
                        tracing::debug!(%peer, %error, "HAP connection closed");
                    }
                });
            }
            Err(error) => {
                tracing::warn!(%error, "HAP accept failed");
            }
        }
        while connections.try_join_next().is_some() {}
    }

    drop(listener);
    let deadline = Instant::now() + config.shutdown_timeout;
    while !connections.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || timeout(remaining, connections.join_next()).await.is_err() {
            connections.abort_all();
            while connections.join_next().await.is_some() {}
            break;
        }
    }
    discovery.retract().await
}

/// Whether a connection arrived on one of the refused local addresses.
fn refused(refuse: &[IpAddr], stream: &TcpStream) -> bool {
    !refuse.is_empty()
        && stream
            .local_addr()
            .map_or(true, |local| refuse.contains(&local.ip().to_canonical()))
}

struct DiscoveryState {
    advertiser: Arc<dyn MdnsAdvertiser>,
    record: Mutex<HapServiceRecord>,
}

impl DiscoveryState {
    async fn set_paired(&self, paired: bool) -> Result<(), HapError> {
        let mut record = self.record.lock().await;
        if record.paired == paired {
            return Ok(());
        }
        self.advertiser.retract(&record.instance_name).await?;
        let mut next = record.clone();
        next.paired = paired;
        self.advertiser.advertise(&next).await?;
        *record = next;
        Ok(())
    }

    async fn retract(&self) -> Result<(), HapError> {
        let record = self.record.lock().await;
        self.advertiser.retract(&record.instance_name).await
    }
}

async fn serve_connection(
    mut stream: TcpStream,
    _peer: SocketAddr,
    config: HapServerConfig,
    bridge: HapBridge,
    pairings: Arc<PairingStore>,
    discovery: Arc<DiscoveryState>,
) -> Result<(), HapError> {
    let mut buffer = ConnectionBuffer::default();
    let mut session = Session::new();
    let mut pair_setup = PairSetup::new(pairings.clone());
    let mut pair_verify = PairVerify::new(pairings.clone());
    let mut record_layer = None;
    let mut subscriptions = HashSet::new();
    let mut events = bridge.subscribe_events();
    let mut pairing_changes = pairings.subscribe_changes();

    loop {
        tokio::select! {
            ready = async {
                if !buffer.bytes.is_empty(){return Ok(1);}
                let mut first=[0u8;1];
                if session.state().is_authenticated() {stream.peek(&mut first).await}
                else {timeout(config.request_timeout,stream.peek(&mut first)).await.unwrap_or(Ok(0))}
            } => {
                if !matches!(ready,Ok(n) if n>0){break;}
                let request=timeout(config.request_timeout,read_request(&mut stream,&mut record_layer,&mut buffer,&config)).await;
                if let Some(id)=session.controller_id(){if pairings.get(id)?.is_none(){break;}}
                let request = match request {
                    Ok(Ok(Some(request))) => request,
                    Ok(Ok(None)) => break,
                    Ok(Err(RequestReadError::Authentication)) => {
                        #[cfg(feature = "session-trace")]
                        eprintln!("HomeKit port={} record authentication failed", config.bind_addr.port());
                        break;
                    }
                    Ok(Err(error)) => {
                        let response = error_response(&error);
                        write_response(&mut stream, record_layer.as_mut(), response).await?;
                        break;
                    }
                    Err(_) => {
                        write_response(
                            &mut stream,
                            record_layer.as_mut(),
                            Response::plain(408, b"request timeout".to_vec()),
                        ).await?;
                        break;
                    }
                };
                let close = request.connection_close;
                let dispatched = dispatch_request(
                    request,
                    &mut session,
                    (&mut pair_setup, &mut pair_verify),
                    &bridge,
                    &pairings,
                    &discovery,
                    &mut subscriptions,
                ).await;
                #[cfg(feature = "session-trace")]
                if record_layer.is_some() {
                    eprintln!("HomeKit port={} HTTP response {}", config.bind_addr.port(), dispatched.response.status);
                }
                write_response(
                    &mut stream,
                    record_layer.as_mut(),
                    dispatched.response,
                ).await?;
                if let Some(preparation) = dispatched.preparation {
                    session.prepare_write(preparation.pid, Duration::from_millis(preparation.ttl));
                }
                if record_layer.is_none() {
                    if let Some(keys) = session.take_session_keys() {
                        record_layer = Some(RecordLayer::accessory(keys));
                        #[cfg(feature = "session-trace")]
                        eprintln!("HomeKit port={} verified session", config.bind_addr.port());
                    }
                }
                if close || dispatched.close_after_response {
                    break;
                }
            }
            event = events.recv(), if session.state().is_authenticated() && !subscriptions.is_empty() => {
                match event {
                    Some(event) => {
                        if let Some(id)=session.controller_id(){if pairings.get(id)?.is_none(){break;}}
                        if subscriptions.contains(&event.0) {
                            let payload=json!({"characteristics":[event_value(event.0,&event.1)]}).to_string().into_bytes();
                            let Some(records) = record_layer.as_mut() else {
                                break;
                            };
                            write_event(&mut stream, records, payload).await?;
                        }
                    }
                    None => break, // Closed or lagged: reconnect and read a fresh snapshot.
                }
            }
            changed = pairing_changes.changed(), if session.state().is_authenticated() => {
                if changed.is_err() {
                    break;
                }
                let Some(controller_id) = session.controller_id() else {
                    break;
                };
                if pairings.get(controller_id)?.is_none() {
                    break;
                }
            }
        }
    }
    session.close();
    Ok(())
}

#[derive(Debug)]
struct Request {
    method: String,
    target: String,
    body: Vec<u8>,
    connection_close: bool,
}

#[derive(Default)]
struct ConnectionBuffer {
    bytes: Vec<u8>,
}

async fn read_request(
    stream: &mut TcpStream,
    record_layer: &mut Option<RecordLayer>,
    buffer: &mut ConnectionBuffer,
    config: &HapServerConfig,
) -> Result<Option<Request>, RequestReadError> {
    let header_end = loop {
        if let Some(position) = find_header_end(&buffer.bytes) {
            break position + 4;
        }
        if buffer.bytes.len() >= config.max_header_bytes {
            return Err(RequestReadError::HeadersTooLarge);
        }
        let chunk = read_transport_chunk(stream, record_layer).await?;
        if chunk.is_empty() {
            return if buffer.bytes.is_empty() {
                Ok(None)
            } else {
                Err(RequestReadError::Malformed("truncated HTTP headers"))
            };
        }
        buffer.bytes.extend_from_slice(&chunk);
    };
    if header_end > config.max_header_bytes {
        return Err(RequestReadError::HeadersTooLarge);
    }

    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut parsed = httparse::Request::new(&mut headers);
    match parsed.parse(&buffer.bytes[..header_end]) {
        Ok(Status::Complete(_)) => {}
        Ok(Status::Partial) => return Err(RequestReadError::Malformed("partial HTTP request")),
        Err(error) => return Err(RequestReadError::MalformedOwned(error.to_string())),
    }
    if parsed.version != Some(1) {
        return Err(RequestReadError::Malformed("HTTP/1.1 required"));
    }
    let method = parsed
        .method
        .ok_or(RequestReadError::Malformed("missing method"))?
        .to_owned();
    let target = parsed
        .path
        .ok_or(RequestReadError::Malformed("missing request target"))?
        .to_owned();
    if target.len() > 2048 || !target.starts_with('/') {
        return Err(RequestReadError::Malformed("invalid request target"));
    }

    let mut content_length = None;
    let mut connection_close = false;
    for header in parsed.headers.iter() {
        if header.name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(RequestReadError::Malformed(
                "Transfer-Encoding is unsupported",
            ));
        }
        if header.name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err(RequestReadError::Malformed("duplicate Content-Length"));
            }
            let value = std::str::from_utf8(header.value)
                .map_err(|_| RequestReadError::Malformed("non-UTF8 Content-Length"))?;
            content_length = Some(
                value
                    .parse::<usize>()
                    .map_err(|_| RequestReadError::Malformed("invalid Content-Length"))?,
            );
        }
        if header.name.eq_ignore_ascii_case("connection")
            && header.value.eq_ignore_ascii_case(b"close")
        {
            connection_close = true;
        }
    }
    let content_length = content_length.unwrap_or(0);
    if content_length > config.max_body_bytes {
        return Err(RequestReadError::BodyTooLarge);
    }
    let request_end = header_end
        .checked_add(content_length)
        .ok_or(RequestReadError::BodyTooLarge)?;
    while buffer.bytes.len() < request_end {
        let chunk = read_transport_chunk(stream, record_layer).await?;
        if chunk.is_empty() {
            return Err(RequestReadError::Malformed("truncated HTTP body"));
        }
        buffer.bytes.extend_from_slice(&chunk);
    }
    let body = buffer.bytes[header_end..request_end].to_vec();
    buffer.bytes.drain(..request_end);
    Ok(Some(Request {
        method,
        target,
        body,
        connection_close,
    }))
}

async fn read_transport_chunk(
    stream: &mut TcpStream,
    record_layer: &mut Option<RecordLayer>,
) -> Result<Vec<u8>, RequestReadError> {
    let Some(records) = record_layer.as_mut() else {
        let mut chunk = vec![0u8; 2048];
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(RequestReadError::Io)?;
        chunk.truncate(read);
        return Ok(chunk);
    };

    let mut length_bytes = [0u8; 2];
    let first = stream
        .read(&mut length_bytes[..1])
        .await
        .map_err(RequestReadError::Io)?;
    if first == 0 {
        return Ok(Vec::new());
    }
    stream
        .read_exact(&mut length_bytes[1..])
        .await
        .map_err(|_| RequestReadError::Authentication)?;
    let length = u16::from_le_bytes(length_bytes) as usize;
    if length > crate::crypto::MAX_RECORD_PLAINTEXT {
        return Err(RequestReadError::Authentication);
    }
    let mut encrypted = vec![0u8; length + RECORD_TAG_BYTES];
    stream
        .read_exact(&mut encrypted)
        .await
        .map_err(|_| RequestReadError::Authentication)?;
    records
        .decrypt(length_bytes, &encrypted)
        .map_err(|_| RequestReadError::Authentication)
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

#[derive(Debug)]
enum RequestReadError {
    Io(std::io::Error),
    Malformed(&'static str),
    MalformedOwned(String),
    HeadersTooLarge,
    BodyTooLarge,
    Authentication,
}

impl std::fmt::Display for RequestReadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "{error}"),
            Self::Malformed(message) => formatter.write_str(message),
            Self::MalformedOwned(message) => formatter.write_str(message),
            Self::HeadersTooLarge => formatter.write_str("HTTP headers too large"),
            Self::BodyTooLarge => formatter.write_str("HTTP body too large"),
            Self::Authentication => formatter.write_str("encrypted HAP record rejected"),
        }
    }
}

fn error_response(error: &RequestReadError) -> Response {
    match error {
        RequestReadError::HeadersTooLarge => Response::plain(431, error.to_string().into_bytes()),
        RequestReadError::BodyTooLarge => Response::plain(413, error.to_string().into_bytes()),
        _ => Response::plain(400, error.to_string().into_bytes()),
    }
}

struct Response {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

impl Response {
    fn plain(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8",
            body,
        }
    }

    fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            content_type: HAP_JSON,
            body: serde_json::to_vec(&value).expect("JSON value serialization cannot fail"),
        }
    }
}

#[derive(serde::Deserialize)]
struct WritePreparation {
    ttl: u64,
    pid: u64,
}

struct DispatchResult {
    response: Response,
    close_after_response: bool,
    preparation: Option<WritePreparation>,
}

impl DispatchResult {
    fn keep(response: Response) -> Self {
        Self {
            response,
            close_after_response: false,
            preparation: None,
        }
    }

    fn close(response: Response) -> Self {
        Self {
            response,
            close_after_response: true,
            preparation: None,
        }
    }
}

async fn dispatch_request(
    request: Request,
    session: &mut Session,
    pair_protocols: (&mut PairSetup, &mut PairVerify),
    bridge: &HapBridge,
    pairings: &Arc<PairingStore>,
    discovery: &DiscoveryState,
    subscriptions: &mut HashSet<(u64, u64)>,
) -> DispatchResult {
    let (pair_setup, pair_verify) = pair_protocols;
    #[cfg(feature = "session-trace")]
    if session.state().is_authenticated() {
        let operation = match (request.method.as_str(), request.target.split('?').next()) {
            ("GET", Some("/accessories")) => "inventory",
            ("GET", Some("/characteristics")) => "read",
            ("PUT", Some("/characteristics")) => "write-or-subscribe",
            ("PUT", Some("/prepare")) => "prepare",
            _ => "other",
        };
        eprintln!("HomeKit authenticated operation={operation}");
    }
    match (
        request.method.as_str(),
        request.target.split('?').next().unwrap_or(""),
    ) {
        ("POST", "/pair-setup") => {
            if request_state(&request.body) == Some(1) && session.begin_pair_setup().is_err() {
                return DispatchResult::close(Response::plain(
                    400,
                    b"invalid Pair-Setup session transition".to_vec(),
                ));
            }
            match pair_setup.handle(&request.body) {
                Ok(result) => {
                    if result.paired {
                        if let Err(error) = discovery.set_paired(true).await {
                            tracing::warn!(%error, "paired state persisted but mDNS update failed");
                        }
                    }
                    if result.terminal {
                        let _ = session.reset_pairing();
                    }
                    DispatchResult::keep(Response {
                        status: 200,
                        content_type: HAP_TLV,
                        body: result.body,
                    })
                }
                Err(error) => {
                    DispatchResult::close(Response::plain(400, error.to_string().into_bytes()))
                }
            }
        }
        ("POST", "/pair-verify") => {
            if request_state(&request.body) == Some(1) && session.begin_pair_verify().is_err() {
                return DispatchResult::close(Response::plain(
                    400,
                    b"invalid Pair-Verify session transition".to_vec(),
                ));
            }
            match pair_verify.handle(&request.body) {
                Ok(result) => {
                    if let Some(authenticated) = result.authenticated {
                        if let Err(error) = session.authenticate(
                            authenticated.controller_id,
                            authenticated.admin,
                            authenticated.keys,
                        ) {
                            return DispatchResult::close(Response::plain(
                                400,
                                error.to_string().into_bytes(),
                            ));
                        }
                    } else if result.terminal {
                        let _ = session.reset_pairing();
                    }
                    DispatchResult::keep(Response {
                        status: 200,
                        content_type: HAP_TLV,
                        body: result.body,
                    })
                }
                Err(error) => {
                    DispatchResult::close(Response::plain(400, error.to_string().into_bytes()))
                }
            }
        }
        _ if !session.state().is_authenticated() => DispatchResult::keep(Response::json(
            470,
            json!({"status": -70401, "message": "Connection Authorization Required"}),
        )),
        ("GET", "/accessories") => DispatchResult::keep(Response::json(200, bridge.description())),
        ("PUT", "/prepare") => match serde_json::from_slice::<WritePreparation>(&request.body) {
            Ok(preparation) if preparation.ttl <= (1_u64 << 53) - 1 => DispatchResult {
                response: Response::json(200, json!({"status":0})),
                close_after_response: false,
                preparation: Some(preparation),
            },
            _ => DispatchResult::keep(Response::plain(400, vec![])),
        },
        ("GET", "/characteristics") => DispatchResult::keep(characteristics_response(
            &request.target,
            bridge,
            subscriptions,
        )),
        ("PUT", "/characteristics") => DispatchResult::keep(
            write_characteristics(
                &request.body,
                bridge,
                subscriptions,
                session
                    .controller_id()
                    .and_then(|id| pairings.get(id).ok().flatten())
                    .is_some_and(|p| p.admin),
                session,
            )
            .await,
        ),
        ("POST", "/pairings") => {
            pairings_response(&request.body, session, pairings, discovery).await
        }
        _ => DispatchResult::keep(Response::plain(404, b"not found".to_vec())),
    }
}

fn request_state(body: &[u8]) -> Option<u8> {
    Tlv8::parse(body).ok()?.byte(TLV_STATE)
}

async fn pairings_response(
    body: &[u8],
    session: &Session,
    pairings: &PairingStore,
    discovery: &DiscoveryState,
) -> DispatchResult {
    let response = |body| Response {
        status: 200,
        content_type: HAP_TLV,
        body,
    };
    let Some(controller_id) = session.controller_id() else {
        return DispatchResult::close(response(tlv_error_response(2, TLV_ERROR_AUTHENTICATION)));
    };
    let authorized = pairings
        .get(controller_id)
        .ok()
        .flatten()
        .is_some_and(|pairing| pairing.admin);
    if !authorized {
        return DispatchResult::keep(response(tlv_error_response(2, TLV_ERROR_AUTHENTICATION)));
    }
    let Ok(tlv) = Tlv8::parse(body) else {
        return DispatchResult::keep(response(tlv_error_response(2, TLV_ERROR_UNKNOWN)));
    };
    if tlv.byte(TLV_STATE) != Some(1) {
        return DispatchResult::keep(response(tlv_error_response(2, TLV_ERROR_UNKNOWN)));
    }

    match tlv.byte(TLV_METHOD) {
        Some(3) => {
            let Some(identifier) = pairing_identifier(&tlv) else {
                return DispatchResult::keep(response(tlv_error_response(2, TLV_ERROR_UNKNOWN)));
            };
            let Some(public_key) = tlv
                .get(TLV_PUBLIC_KEY)
                .and_then(|value| <[u8; 32]>::try_from(value).ok())
            else {
                return DispatchResult::keep(response(tlv_error_response(2, TLV_ERROR_UNKNOWN)));
            };
            let Some(admin) = tlv
                .byte(TLV_PERMISSIONS)
                .and_then(|permission| match permission {
                    0 => Some(false),
                    1 => Some(true),
                    _ => None,
                })
            else {
                return DispatchResult::keep(response(tlv_error_response(2, TLV_ERROR_UNKNOWN)));
            };
            let pairing = ControllerPairing {
                controller_id: identifier,
                public_key,
                admin,
            };
            match pairings.upsert(pairing) {
                Ok(()) => {
                    DispatchResult::keep(response(encode_items([(TLV_STATE, [2].as_slice())])))
                }
                Err(HapError::PairingCapacity) => {
                    DispatchResult::keep(response(tlv_error_response(2, TLV_ERROR_MAX_PEERS)))
                }
                Err(_) => DispatchResult::keep(response(tlv_error_response(2, TLV_ERROR_UNKNOWN))),
            }
        }
        Some(4) => {
            let Some(identifier) = pairing_identifier(&tlv) else {
                return DispatchResult::keep(response(tlv_error_response(2, TLV_ERROR_UNKNOWN)));
            };
            if pairings.remove_hap(&identifier).is_err() {
                return DispatchResult::keep(response(tlv_error_response(2, TLV_ERROR_UNKNOWN)));
            }
            let paired = pairings.is_paired().unwrap_or(true);
            if let Err(error) = discovery.set_paired(paired).await {
                tracing::warn!(%error, "pairing removal persisted but mDNS update failed");
            }
            let removed_current = pairings.get(controller_id).ok().flatten().is_none();
            let result = response(encode_items([(TLV_STATE, [2].as_slice())]));
            if removed_current {
                DispatchResult::close(result)
            } else {
                DispatchResult::keep(result)
            }
        }
        Some(5) => {
            let Ok(records) = pairings.list() else {
                return DispatchResult::keep(response(tlv_error_response(2, TLV_ERROR_UNKNOWN)));
            };
            let mut body = encode_items([(TLV_STATE, [2].as_slice())]);
            for (index, pairing) in records.iter().enumerate() {
                if index != 0 {
                    body.extend_from_slice(&[TLV_SEPARATOR, 0]);
                }
                body.extend_from_slice(&encode_items([
                    (TLV_IDENTIFIER, pairing.controller_id.as_bytes()),
                    (TLV_PUBLIC_KEY, pairing.public_key.as_slice()),
                    (TLV_PERMISSIONS, [u8::from(pairing.admin)].as_slice()),
                ]));
            }
            DispatchResult::keep(response(body))
        }
        _ => DispatchResult::keep(response(tlv_error_response(2, TLV_ERROR_UNKNOWN))),
    }
}

fn pairing_identifier(tlv: &Tlv8) -> Option<String> {
    let value = tlv.get(TLV_IDENTIFIER)?;
    if value.is_empty() || value.len() > 64 {
        return None;
    }
    let identifier = std::str::from_utf8(value).ok()?;
    if identifier.chars().any(char::is_control) {
        return None;
    }
    Some(identifier.to_owned())
}

fn characteristics_response(
    target: &str,
    bridge: &HapBridge,
    subscriptions: &HashSet<(u64, u64)>,
) -> Response {
    let query = target.split_once('?').map_or("", |(_, q)| q);
    let Some(ids) = query.split('&').find_map(|q| q.strip_prefix("id=")) else {
        return Response::plain(400, vec![]);
    };
    let mut entries = Vec::new();
    let mut failed = false;
    for id in ids.split(',') {
        let Some(key @ (aid, iid)) = parse_aid_iid(id) else {
            return Response::plain(400, vec![]);
        };
        let mut row = match bridge.read(key) {
            Ok(value) => json!({"aid":aid,"iid":iid,"value":value}),
            Err(status) => {
                failed = true;
                json!({"aid":aid,"iid":iid,"status":status})
            }
        };
        if let Some(metadata) = bridge.metadata(key) {
            for (param, fields) in [
                (
                    "meta=1",
                    &["format", "minValue", "maxValue", "minStep", "valid-values"][..],
                ),
                ("type=1", &["type"]),
                ("perms=1", &["perms"]),
            ] {
                if query.split('&').any(|p| p == param) {
                    for &field in fields {
                        if let Some(v) = metadata.get(field) {
                            row[field] = v.clone();
                        }
                    }
                }
            }
            if query.split('&').any(|p| p == "ev=1") {
                row["ev"] = json!(subscriptions.contains(&key));
            }
        }
        entries.push(row);
    }
    if failed {
        for row in &mut entries {
            if row.get("status").is_none() {
                row["status"] = json!(0);
            }
        }
    }
    Response::json(
        if failed { 207 } else { 200 },
        json!({"characteristics":entries}),
    )
}

async fn write_characteristics(
    body: &[u8],
    bridge: &HapBridge,
    subs: &mut HashSet<(u64, u64)>,
    admin: bool,
    session: &mut Session,
) -> Response {
    let Ok(doc) = serde_json::from_slice::<Value>(body) else {
        return Response::plain(400, vec![]);
    };
    let Some(items) = doc["characteristics"].as_array() else {
        return Response::plain(400, vec![]);
    };
    let timed = match doc.get("pid") {
        None => None,
        Some(pid) => match pid.as_u64() {
            Some(pid) => Some(session.consume_write(pid)),
            None => return Response::plain(400, vec![]),
        },
    };
    let mut failed = false;
    let mut entries = Vec::new();
    for item in items {
        let (Some(aid), Some(iid)) = (item["aid"].as_u64(), item["iid"].as_u64()) else {
            return Response::plain(400, vec![]);
        };
        let key = (aid, iid);
        let result = async {
            if timed == Some(false) {
                return Err(-70410);
            }
            if let Some(v) = item.get("value") {
                bridge.permits(key, "pw")?;
                if timed.is_none() && bridge.permits(key, "tw").is_ok() {
                    return Err(-70410);
                }
                if !admin {
                    return Err(-70401);
                }
                bridge.control.write(key, v).await?;
            }
            if let Some(ev) = item.get("ev") {
                bridge.permits(key, "ev")?;
                if ev.as_bool().ok_or(-70410)? {
                    subs.insert(key);
                } else {
                    subs.remove(&key);
                }
            } else if item.get("value").is_none() {
                return Err(-70410);
            }
            Ok(())
        }
        .await;
        #[cfg(feature = "session-trace")]
        if item.get("value").is_some() {
            eprintln!("HomeKit value write aid={aid} iid={iid} admin={admin} status={}",
                result.as_ref().err().copied().unwrap_or(0));
        }
        failed |= result.is_err();
        entries.push(json!({"aid":aid,"iid":iid,"status":result.err().unwrap_or(0)}));
    }
    if failed {
        Response::json(207, json!({"characteristics":entries}))
    } else {
        Response {
            status: 204,
            content_type: HAP_JSON,
            body: vec![],
        }
    }
}

fn parse_aid_iid(value: &str) -> Option<(u64, u64)> {
    let (aid, iid) = value.split_once('.')?;
    Some((aid.parse().ok()?, iid.parse().ok()?))
}

async fn write_response(
    stream: &mut TcpStream,
    records: Option<&mut RecordLayer>,
    response: Response,
) -> Result<(), HapError> {
    let reason = match response.status {
        200 => "OK",
        204 => "No Content",
        207 => "Multi-Status",
        400 => "Bad Request",
        404 => "Not Found",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        470 => "Connection Authorization Required",
        _ => "Error",
    };
    let mut message = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\r\n",
        response.status,
        reason,
        response.content_type,
        response.body.len()
    )
    .into_bytes();
    message.extend_from_slice(&response.body);
    write_transport(stream, records, &message).await
}

async fn write_event(
    stream: &mut TcpStream,
    records: &mut RecordLayer,
    body: Vec<u8>,
) -> Result<(), HapError> {
    let mut message = format!(
        "EVENT/1.0 200 OK\r\nContent-Type: {HAP_JSON}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    message.extend_from_slice(&body);
    write_transport(stream, Some(records), &message).await
}

async fn write_transport(
    stream: &mut TcpStream,
    records: Option<&mut RecordLayer>,
    plaintext: &[u8],
) -> Result<(), HapError> {
    let output = match records {
        Some(records) => records.encrypt(plaintext)?,
        None => plaintext.to_vec(),
    };
    stream
        .write_all(&output)
        .await
        .map_err(|error| HapError::Server(format!("write HAP transport: {error}")))
}

#[cfg(test)]
mod refuse_tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[tokio::test]
    async fn refuses_only_the_listed_local_addresses() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap());
        let (accepted, _client) = tokio::join!(listener.accept(), client);
        let (stream, _) = accepted.unwrap();
        assert!(!refused(&[], &stream));
        assert!(!refused(&["192.0.2.1".parse().unwrap()], &stream));
        assert!(refused(&[Ipv4Addr::LOCALHOST.into()], &stream));
    }
}
