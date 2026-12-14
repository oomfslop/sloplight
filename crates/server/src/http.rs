use std::convert::Infallible;
use std::ffi::c_void;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, ready};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Limited};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::header::{CONNECTION, HeaderName, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use log::{debug, warn};
use percent_encoding::percent_decode;
use rustls::client::danger::HandshakeSignatureValid;
use rustls::crypto::{CryptoProvider, verify_tls13_signature_with_raw_key};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, SubjectPublicKeyInfoDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, ServerConfig, SignatureScheme,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpSocket, TcpStream};
use tokio::runtime::{self, Handle};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_rustls::TlsAcceptor;
use webpki::RawPublicKeyEntity;

#[repr(C)]
pub struct RawStr {
    data: *const u8,
    length: usize,
}

impl From<&[u8]> for RawStr {
    fn from(bytes: &[u8]) -> Self {
        RawStr {
            data: bytes.as_ptr(),
            length: bytes.len(),
        }
    }
}

impl From<&str> for RawStr {
    fn from(s: &str) -> Self {
        s.as_bytes().into()
    }
}

impl RawStr {
    pub unsafe fn as_bytes<'a>(&self) -> &'a [u8] {
        if self.length == 0 {
            return &[];
        }
        unsafe { std::slice::from_raw_parts(self.data, self.length) }
    }
}

#[repr(C)]
pub struct RawHeader {
    pub name: RawStr,
    pub value: RawStr,
}

#[repr(C)]
pub struct RawRequest {
    method: RawStr,
    path: RawStr,
    query: RawStr,
    query_pairs: *const RawHeader,
    query_pair_count: usize,
    headers: *const RawHeader,
    header_count: usize,
    body: RawStr,
    remote_address: RawStr,
    remote_port: u16,
    local_address: RawStr,
    local_port: u16,
    peer_certificate: RawStr,
    connection: u64,
    /// The pairing grant the connection was admitted under, 0 until then
    pub grant: u64,
}

impl RawRequest {
    pub fn method(&self) -> &str {
        unsafe { std::str::from_utf8_unchecked(self.method.as_bytes()) }
    }

    pub fn path(&self) -> &str {
        unsafe { std::str::from_utf8_unchecked(self.path.as_bytes()) }
    }

    pub fn body(&self) -> &[u8] {
        unsafe { self.body.as_bytes() }
    }

    pub fn query(&self) -> &[u8] {
        unsafe { self.query.as_bytes() }
    }

    pub fn peer_certificate(&self) -> &[u8] {
        unsafe { self.peer_certificate.as_bytes() }
    }

    /// As the socket reports it, unlike get_remote_address
    pub fn get_peer_address(&self) -> &str {
        unsafe { std::str::from_utf8_unchecked(self.remote_address.as_bytes()) }
    }

    pub fn get_local_address(&self) -> &str {
        unsafe { std::str::from_utf8_unchecked(self.local_address.as_bytes()) }
    }

    pub fn get_headers(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        let headers = unsafe { std::slice::from_raw_parts(self.headers, self.header_count) };
        headers
            .iter()
            .map(|header| unsafe { (header.name.as_bytes(), header.value.as_bytes()) })
    }

    pub fn get_header(&self, name: &str) -> Option<String> {
        let headers = unsafe { std::slice::from_raw_parts(self.headers, self.header_count) };
        headers
            .iter()
            .find(|header| unsafe { header.name.as_bytes() }.eq_ignore_ascii_case(name.as_bytes()))
            .map(|header| String::from_utf8_lossy(unsafe { header.value.as_bytes() }).into_owned())
    }

    /// IPv4 clients of a dual-stack socket as IPv4 addresses
    pub fn get_remote_address(&self) -> String {
        let address = unsafe { std::str::from_utf8_unchecked(self.remote_address.as_bytes()) };
        address
            .parse::<std::net::IpAddr>()
            .map_or_else(|_| address.into(), |ip| ip.to_canonical().to_string())
    }

    pub fn get_query(&self, name: &str) -> Option<&[u8]> {
        self.get_query_pairs()
            .find(|(pair, _)| *pair == name.as_bytes())
            .map(|(_, value)| value)
    }

    pub fn get_query_pairs(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        let pairs = unsafe { std::slice::from_raw_parts(self.query_pairs, self.query_pair_count) };
        pairs
            .iter()
            .map(|pair| unsafe { (pair.name.as_bytes(), pair.value.as_bytes()) })
    }

    /// A copy that outlives the call the request came with
    pub fn copy(&self) -> OwnedRequest {
        let mut buffers: Vec<Box<[u8]>> = Vec::new();
        let mut copy = |value: &RawStr| {
            let buffer: Box<[u8]> = unsafe { value.as_bytes() }.into();
            let copied = RawStr::from(&*buffer);
            buffers.push(buffer);
            copied
        };
        let mut copy_pairs = |pairs: *const RawHeader, count: usize| -> Vec<RawHeader> {
            unsafe { std::slice::from_raw_parts(pairs, count) }
                .iter()
                .map(|pair| RawHeader {
                    name: copy(&pair.name),
                    value: copy(&pair.value),
                })
                .collect()
        };
        let headers = copy_pairs(self.headers, self.header_count);
        let query_pairs = copy_pairs(self.query_pairs, self.query_pair_count);
        let info = RawRequest {
            method: copy(&self.method),
            path: copy(&self.path),
            query: copy(&self.query),
            query_pairs: query_pairs.as_ptr(),
            query_pair_count: query_pairs.len(),
            headers: headers.as_ptr(),
            header_count: headers.len(),
            body: copy(&self.body),
            remote_address: copy(&self.remote_address),
            remote_port: self.remote_port,
            local_address: copy(&self.local_address),
            local_port: self.local_port,
            peer_certificate: copy(&self.peer_certificate),
            connection: self.connection,
            grant: self.grant,
        };
        OwnedRequest {
            _buffers: buffers,
            _pairs: [headers, query_pairs],
            info,
        }
    }
}

pub struct OwnedRequest {
    _buffers: Vec<Box<[u8]>>,
    _pairs: [Vec<RawHeader>; 2],
    info: RawRequest,
}

unsafe impl Send for OwnedRequest {}

impl std::ops::Deref for OwnedRequest {
    type Target = RawRequest;

    fn deref(&self) -> &RawRequest {
        &self.info
    }
}

/// Answers the request and returns true if it's one of its routes, taking the request. It may
/// admit the connection by setting the grant.
pub type Route = fn(info: &mut RawRequest, request: *mut HttpRequest) -> bool;

pub type HandleRequest =
    unsafe extern "C" fn(context: *mut c_void, request: *mut HttpRequest, info: *const RawRequest);
pub type CloseConnection = unsafe extern "C" fn(context: *mut c_void, connection: u64);
pub type Done = unsafe extern "C" fn(context: *mut c_void, ok: bool);

struct Callbacks {
    context: *mut c_void,
    route: Option<Route>,
    handle: HandleRequest,
    closed: Option<CloseConnection>,
}

unsafe impl Send for Callbacks {}
unsafe impl Sync for Callbacks {}

pub struct Callback {
    context: *mut c_void,
    done: Option<Done>,
}

unsafe impl Send for Callback {}

impl Callback {
    pub fn new(context: *mut c_void, done: Option<Done>) -> Self {
        Callback { context, done }
    }

    pub fn from_fn(done: impl FnOnce(bool) + Send + 'static) -> Self {
        type Boxed = Box<dyn FnOnce(bool) + Send>;
        unsafe extern "C" fn call(context: *mut c_void, ok: bool) {
            let done = unsafe { Box::from_raw(context.cast::<Boxed>()) };
            done(ok);
        }
        let done: Boxed = Box::new(done);
        Callback::new(Box::into_raw(Box::new(done)).cast(), Some(call))
    }

    pub fn call(mut self, ok: bool) {
        if let Some(done) = self.done.take() {
            unsafe { done(self.context, ok) };
        }
    }
}

impl Drop for Callback {
    fn drop(&mut self) {
        if let Some(done) = self.done.take() {
            unsafe { done(self.context, false) };
        }
    }
}

struct Chunk {
    data: Bytes,
    sent: Callback,
}

pub struct ResponseBody {
    chunks: mpsc::UnboundedReceiver<Chunk>,
    length: Option<u64>,
    pending: Option<Callback>,
}

impl Body for ResponseBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if let Some(sent) = self.pending.take() {
            sent.call(true);
        }
        Poll::Ready(ready!(self.chunks.poll_recv(cx)).map(|chunk| {
            self.pending = Some(chunk.sent);
            Ok(Frame::data(chunk.data))
        }))
    }

    fn size_hint(&self) -> SizeHint {
        self.length.map(SizeHint::with_exact).unwrap_or_default()
    }
}

impl Drop for ResponseBody {
    fn drop(&mut self) {
        if let Some(sent) = self.pending.take() {
            sent.call(true);
        }
    }
}

fn create_body(
    chunk: Option<Chunk>,
    last: bool,
) -> (ResponseBody, Option<mpsc::UnboundedSender<Chunk>>) {
    let (sender, chunks) = mpsc::unbounded_channel();
    let length = last.then(|| chunk.as_ref().map_or(0, |c| c.data.len() as u64));
    if let Some(chunk) = chunk {
        let _ = sender.send(chunk);
    }
    let body = ResponseBody {
        chunks,
        length,
        pending: None,
    };
    (body, (!last).then_some(sender))
}

fn create_status_response(status: StatusCode) -> Response<ResponseBody> {
    let mut response = Response::new(create_body(None, true).0);
    *response.status_mut() = status;
    response
}

pub struct HttpRequest {
    response: Option<oneshot::Sender<Response<ResponseBody>>>,
    body: Option<mpsc::UnboundedSender<Chunk>>,
    alive: watch::Receiver<()>,
    runtime: Handle,
}

impl HttpRequest {
    pub fn write(
        &mut self,
        status: u16,
        headers: &[RawHeader],
        close: bool,
        data: &[u8],
        last: bool,
        sent: Callback,
    ) {
        let chunk = Chunk {
            data: Bytes::copy_from_slice(data),
            sent,
        };
        if let Some(response) = self.response.take() {
            let (body, sender) = create_body(Some(chunk), last);
            let mut response_head = Response::new(body);
            *response_head.status_mut() =
                StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            for header in headers {
                let (name, value) = unsafe { (header.name.as_bytes(), header.value.as_bytes()) };
                match (HeaderName::from_bytes(name), HeaderValue::from_bytes(value)) {
                    (Ok(name), Ok(value)) => {
                        response_head.headers_mut().append(name, value);
                    }
                    _ => warn!(
                        "Dropping invalid response header {}",
                        String::from_utf8_lossy(name)
                    ),
                }
            }
            if close && !response_head.headers().contains_key(CONNECTION) {
                response_head
                    .headers_mut()
                    .insert(CONNECTION, HeaderValue::from_static("close"));
            }
            self.body = sender;
            let _ = response.send(response_head);
        } else if let Some(body) = &self.body {
            let _ = body.send(chunk);
        }
        if last {
            self.body = None;
        }
    }

    pub fn respond(&mut self, status: u16, headers: &[(&str, &str)], body: &[u8]) {
        let headers: Vec<_> = headers
            .iter()
            .map(|(name, value)| RawHeader {
                name: (*name).into(),
                value: (*value).into(),
            })
            .collect();
        self.write(
            status,
            &headers,
            false,
            body,
            true,
            Callback::new(std::ptr::null_mut(), None),
        );
    }

    pub fn connected(&self) -> bool {
        self.alive.has_changed().is_ok()
    }

    pub fn watch(&self, timeout: Duration, ended: Callback) {
        let mut alive = self.alive.clone();
        self.runtime.spawn(async move {
            let expired = tokio::select! {
                _ = alive.changed() => false,
                _ = tokio::time::sleep(timeout) => true,
            };
            ended.call(expired);
        });
    }
}

#[derive(Debug)]
struct AnyClientCertificate(Arc<CryptoProvider>);

impl ClientCertVerifier for AnyClientCertificate {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let spki = get_public_key(cert)?;
        let key = RawPublicKeyEntity::try_from(&spki).map_err(|_| CertificateError::BadEncoding)?;
        let verifiers = self
            .0
            .signature_verification_algorithms
            .mapping
            .iter()
            .find(|(scheme, _)| *scheme == dss.scheme)
            .map_or(&[][..], |(_, verifiers)| verifiers);
        if verifiers.iter().any(|verifier| {
            key.verify_signature(*verifier, message, dss.signature())
                .is_ok()
        }) {
            Ok(HandshakeSignatureValid::assertion())
        } else {
            Err(CertificateError::BadSignature.into())
        }
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature_with_raw_key(
            message,
            &get_public_key(cert)?,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// webpki rejects the X.509 v1 certificates some clients pair with, so only their key is used
fn get_public_key(
    cert: &CertificateDer<'_>,
) -> Result<SubjectPublicKeyInfoDer<'static>, rustls::Error> {
    let (_, cert) =
        x509_parser::parse_x509_certificate(cert).map_err(|_| CertificateError::BadEncoding)?;
    Ok(SubjectPublicKeyInfoDer::from(
        cert.tbs_certificate.subject_pki.raw.to_vec(),
    ))
}

pub fn create_tls_acceptor(
    cert_pem: &str,
    key_pem: &str,
    client_certificates: bool,
) -> Result<TlsAcceptor, Box<dyn std::error::Error>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let certs =
        CertificateDer::pem_slice_iter(cert_pem.as_bytes()).collect::<Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())?;
    let builder = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?;
    let builder = if client_certificates {
        builder.with_client_cert_verifier(Arc::new(AnyClientCertificate(provider)))
    } else {
        builder.with_no_client_auth()
    };
    Ok(TlsAcceptor::from(Arc::new(
        builder.with_single_cert(certs, key)?,
    )))
}

pub struct Server {
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.shutdown.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Connection {
    id: u64,
    remote: SocketAddr,
    local: SocketAddr,
    peer_certificate: Vec<u8>,
    grant: AtomicU64,
}

struct CloseGuard(Arc<Callbacks>, u64);

impl Drop for CloseGuard {
    fn drop(&mut self) {
        if let Some(closed) = self.0.closed {
            unsafe { closed(self.0.context, self.1) };
        }
    }
}

pub fn listen(
    address: &str,
    port: u16,
    name: String,
    mut accepted: impl FnMut(TcpStream, SocketAddr) + Send + 'static,
) -> io::Result<Server> {
    let runtime = runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let address = SocketAddr::new(address.parse().map_err(io::Error::other)?, port);
    let listener = runtime.block_on(async {
        let socket = if address.is_ipv4() {
            TcpSocket::new_v4()
        } else {
            TcpSocket::new_v6()
        }?;
        socket.set_reuseaddr(true)?;
        socket.bind(address)?;
        socket.listen(1024)
    })?;
    let (shutdown, mut stopped) = oneshot::channel();
    let thread = thread::Builder::new().name(name).spawn(move || {
        runtime.block_on(async move {
            loop {
                tokio::select! {
                    _ = &mut stopped => return,
                    result = listener.accept() => match result {
                        Ok((stream, remote)) => accepted(stream, remote),
                        Err(e) => {
                            warn!("Couldn't accept a connection: {e}");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    },
                }
            }
        })
    })?;
    Ok(Server {
        shutdown: Some(shutdown),
        thread: Some(thread),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn serve(
    address: &str,
    port: u16,
    tls: Option<TlsAcceptor>,
    max_body: usize,
    context: *mut c_void,
    route: Option<Route>,
    handle: HandleRequest,
    closed: Option<CloseConnection>,
) -> io::Result<Server> {
    let callbacks = Arc::new(Callbacks {
        context,
        route,
        handle,
        closed,
    });
    let mut next_id = 0;
    listen(
        address,
        port,
        format!("http:{port}"),
        move |stream, remote| {
            next_id += 1;
            tokio::spawn(serve_connection(
                stream,
                remote,
                next_id,
                tls.clone(),
                max_body,
                callbacks.clone(),
            ));
        },
    )
}

async fn serve_connection(
    stream: TcpStream,
    remote: SocketAddr,
    id: u64,
    tls: Option<TlsAcceptor>,
    max_body: usize,
    callbacks: Arc<Callbacks>,
) {
    let _closed = CloseGuard(callbacks.clone(), id);
    let _ = stream.set_nodelay(true);
    let Ok(local) = stream.local_addr() else {
        return;
    };
    let Some(tls) = tls else {
        let connection = Connection {
            id,
            remote,
            local,
            peer_certificate: Vec::new(),
            grant: AtomicU64::new(0),
        };
        serve_http(stream, connection, max_body, callbacks).await;
        return;
    };
    let stream = match tokio::time::timeout(Duration::from_secs(10), tls.accept(stream)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => {
            debug!("TLS handshake with {remote} failed: {e}");
            return;
        }
        Err(_) => {
            debug!("TLS handshake with {remote} timed out");
            return;
        }
    };
    let peer_certificate = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|certs| certs.first())
        .map(|cert| cert.to_vec());
    let connection = Connection {
        id,
        remote,
        local,
        peer_certificate: peer_certificate.unwrap_or_default(),
        grant: AtomicU64::new(0),
    };
    serve_http(stream, connection, max_body, callbacks).await
}

async fn serve_http(
    io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    connection: Connection,
    max_body: usize,
    callbacks: Arc<Callbacks>,
) {
    let connection = Arc::new(connection);
    let service = service_fn(|request| {
        handle_request(request, connection.clone(), max_body, callbacks.clone())
    });
    if let Err(e) = http1::Builder::new()
        .timer(TokioTimer::new())
        .title_case_headers(true)
        .serve_connection(TokioIo::new(io), service)
        .await
    {
        debug!("HTTP connection from {} ended: {e}", connection.remote);
    }
}

async fn handle_request(
    request: Request<Incoming>,
    connection: Arc<Connection>,
    max_body: usize,
    callbacks: Arc<Callbacks>,
) -> Result<Response<ResponseBody>, Infallible> {
    let (head, body) = request.into_parts();
    let Ok(body) = Limited::new(body, max_body).collect().await else {
        return Ok(create_status_response(StatusCode::PAYLOAD_TOO_LARGE));
    };
    let body = body.to_bytes();
    let (sender, response) = oneshot::channel();
    let (_alive, alive) = watch::channel(());
    let request = Box::into_raw(Box::new(HttpRequest {
        response: Some(sender),
        body: None,
        alive,
        runtime: Handle::current(),
    }));
    call_handler(&callbacks, request, &head, &body, &connection);
    Ok(response
        .await
        .unwrap_or_else(|_| create_status_response(StatusCode::INTERNAL_SERVER_ERROR)))
}

/// The named pairs of a query, values decoded
pub fn parse_query(query: &str) -> Vec<(&str, Vec<u8>)> {
    query
        .split('&')
        .filter_map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            let value: Vec<u8> = percent_decode(value.replace('+', " ").as_bytes()).collect();
            (!name.is_empty()).then_some((name, value))
        })
        .collect()
}

fn call_handler(
    callbacks: &Callbacks,
    request: *mut HttpRequest,
    head: &hyper::http::request::Parts,
    body: &[u8],
    connection: &Connection,
) {
    let raw = |(name, value): (&str, &[u8])| RawHeader {
        name: name.into(),
        value: value.into(),
    };
    let headers: Vec<_> = head
        .headers
        .iter()
        .map(|(name, value)| raw((name.as_str(), value.as_bytes())))
        .collect();
    let query = head.uri.query().unwrap_or_default();
    let query_values = parse_query(query);
    let query_pairs: Vec<_> = query_values
        .iter()
        .map(|(name, value)| raw((name, value)))
        .collect();
    let remote_address = connection.remote.ip().to_string();
    let local_address = connection.local.ip().to_string();
    let mut info = RawRequest {
        method: head.method.as_str().into(),
        path: head.uri.path().into(),
        query: query.into(),
        query_pairs: query_pairs.as_ptr(),
        query_pair_count: query_pairs.len(),
        headers: headers.as_ptr(),
        header_count: headers.len(),
        body: body.into(),
        remote_address: remote_address.as_str().into(),
        remote_port: connection.remote.port(),
        local_address: local_address.as_str().into(),
        local_port: connection.local.port(),
        peer_certificate: connection.peer_certificate.as_slice().into(),
        connection: connection.id,
        grant: connection.grant.load(Ordering::Relaxed),
    };
    if let Some(route) = callbacks.route {
        let handled = route(&mut info, request);
        connection.grant.store(info.grant, Ordering::Relaxed);
        if handled {
            return;
        }
    }
    unsafe { (callbacks.handle)(callbacks.context, request, &info) };
}
