//! Local loopback WebDAV server backed by an `AfcClient`.

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use anyhow::Result;
use axum::body::{Body, BodyDataStream};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use bytes::Bytes;
use futures_util::Stream;
use ios_core::afc::{AfcClient, AfcError, AfcStatusCode};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, Mutex};
use tokio_stream::wrappers::ReceiverStream;

const MAX_CHUNK_SIZE: usize = 4 * 1024 * 1024;
const ALLOW_READ_WRITE: &str =
    "OPTIONS, PROPFIND, PROPPATCH, GET, HEAD, PUT, MKCOL, DELETE, MOVE, COPY";
const ALLOW_READ_ONLY: &str = "OPTIONS, PROPFIND, GET, HEAD";

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(clap::Args)]
pub(super) struct WebdavArgs {
    /// Remote AFC directory exposed as the WebDAV root
    #[arg(default_value = "/")]
    pub(super) path: String,
    /// Loopback host/IP to bind (literal loopback IP or localhost)
    #[arg(long, default_value = "127.0.0.1")]
    pub(super) host: String,
    /// TCP port to bind
    #[arg(long, default_value_t = 8080)]
    pub(super) port: u16,
    /// Serve read-only (reject PUT, MKCOL, DELETE, MOVE, COPY)
    #[arg(long)]
    pub(super) readonly: bool,
    #[command(flatten)]
    pub(super) access: crate::access::ServerAccessArgs,
    #[command(flatten)]
    pub(super) boundary: crate::access::HttpBoundaryArgs,
}

pub(super) struct PreparedWebdav {
    root: String,
    addr: IpAddr,
    port: u16,
    readonly: bool,
    access: crate::access::AccessControl,
    build_boundary: Box<dyn FnOnce(SocketAddr) -> crate::access::HttpBoundary + Send>,
}

pub(super) async fn prepare(args: WebdavArgs) -> Result<PreparedWebdav> {
    let root =
        normalize_dav_path(&args.path).map_err(|_| anyhow::anyhow!("invalid WebDAV root path"))?;
    let boundary = args.boundary.validate()?;
    let (addr, access) = args.access.load(&args.host).await?;
    Ok(PreparedWebdav {
        root,
        addr,
        port: args.port,
        readonly: args.readonly,
        access,
        build_boundary: Box::new(move |local_addr| boundary.for_listener(local_addr)),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DavEntryStat {
    is_dir: bool,
    is_regular: bool,
    size: u64,
    mtime_secs: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DavError {
    NotFound,
    Forbidden,
    Conflict,
    AlreadyExists,
    Internal,
}

impl DavError {
    fn from_afc(err: &AfcError) -> Self {
        match err {
            AfcError::Status(AfcStatusCode::ObjectNotFound) => Self::NotFound,
            AfcError::Status(AfcStatusCode::PermDenied) => Self::Forbidden,
            AfcError::Status(AfcStatusCode::ObjectExists) => Self::AlreadyExists,
            AfcError::Status(AfcStatusCode::DirNotEmpty) => Self::Conflict,
            _ => Self::Internal,
        }
    }

    fn status_code(self) -> StatusCode {
        match self {
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::Conflict => StatusCode::CONFLICT,
            Self::AlreadyExists => StatusCode::METHOD_NOT_ALLOWED,
            Self::Internal => StatusCode::BAD_GATEWAY,
        }
    }
}

trait DavBackend: Send + Sync + 'static {
    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<DavEntryStat, DavError>>;
    fn list_dir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Vec<String>, DavError>>;
    fn read_stream(&self, path: String, size: u64) -> BoxFuture<'static, Result<Body, DavError>>;
    fn write_stream<'a>(&'a self, path: &'a str, body: Body)
        -> BoxFuture<'a, Result<(), DavError>>;
    fn make_dir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), DavError>>;
    fn remove_all<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), DavError>>;
    fn rename<'a>(&'a self, from: &'a str, to: &'a str) -> BoxFuture<'a, Result<(), DavError>>;
    fn copy_entry<'a>(&'a self, from: &'a str, to: &'a str) -> BoxFuture<'a, Result<(), DavError>>;
}

struct AfcDavBackend<S> {
    afc: Arc<Mutex<AfcClient<S>>>,
}

impl<S> AfcDavBackend<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    fn new(afc: AfcClient<S>) -> Self {
        Self {
            afc: Arc::new(Mutex::new(afc)),
        }
    }
}

impl<S> DavBackend for AfcDavBackend<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<DavEntryStat, DavError>> {
        Box::pin(async move {
            let mut afc = self.afc.lock().await;
            let info = afc
                .stat_info(path)
                .await
                .map_err(|e| DavError::from_afc(&e))?;
            Ok(stat_from_afc(&info))
        })
    }

    fn list_dir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Vec<String>, DavError>> {
        Box::pin(async move {
            let mut afc = self.afc.lock().await;
            let mut entries = afc
                .list_dir(path)
                .await
                .map_err(|e| DavError::from_afc(&e))?;
            entries.sort();
            Ok(entries)
        })
    }

    fn read_stream(&self, path: String, size: u64) -> BoxFuture<'static, Result<Body, DavError>> {
        let afc = Arc::clone(&self.afc);
        Box::pin(async move {
            if size == 0 {
                return Ok(Body::empty());
            }
            let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(2);
            tokio::spawn(async move {
                let mut client = afc.lock().await;
                let fd = match client
                    .open_file(&path, AfcClient::<S>::FILE_MODE_READ_ONLY)
                    .await
                {
                    Ok(fd) => fd,
                    Err(err) => {
                        let diagnostic = ios_core::redaction::diagnostic_error(&err).to_string();
                        let _ = tx.send(Err(std::io::Error::other(diagnostic))).await;
                        return;
                    }
                };
                let mut offset = 0u64;
                let mut remaining = size;
                while remaining > 0 {
                    let to_read = remaining.min(MAX_CHUNK_SIZE as u64);
                    match client.pread(fd, to_read, offset).await {
                        Ok(chunk) if chunk.is_empty() => break,
                        Ok(chunk) => {
                            let len = chunk.len() as u64;
                            offset = offset.saturating_add(len);
                            remaining = remaining.saturating_sub(len);
                            if tx.send(Ok(chunk)).await.is_err() {
                                break;
                            }
                        }
                        Err(err) => {
                            let diagnostic =
                                ios_core::redaction::diagnostic_error(&err).to_string();
                            let _ = tx.send(Err(std::io::Error::other(diagnostic))).await;
                            break;
                        }
                    }
                }
                if let Err(err) = client.close_file(fd).await {
                    tracing::warn!(
                        path = %ios_core::redaction::diagnostic_id(&path),
                        error = %ios_core::redaction::diagnostic_error(&err),
                        "failed to close AFC handle after WebDAV GET"
                    );
                }
            });
            Ok(Body::from_stream(ReceiverStream::new(rx)))
        })
    }

    fn write_stream<'a>(
        &'a self,
        path: &'a str,
        body: Body,
    ) -> BoxFuture<'a, Result<(), DavError>> {
        Box::pin(async move {
            let mut afc = self.afc.lock().await;
            let mut reader = BodyAsyncRead::new(body.into_data_stream());
            afc.write_file_from_reader(path, &mut reader)
                .await
                .map_err(|e| DavError::from_afc(&e))
        })
    }

    fn make_dir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), DavError>> {
        Box::pin(async move {
            let mut afc = self.afc.lock().await;
            afc.make_dir(path).await.map_err(|e| DavError::from_afc(&e))
        })
    }

    fn remove_all<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), DavError>> {
        Box::pin(async move {
            let mut afc = self.afc.lock().await;
            afc.remove_all(path)
                .await
                .map_err(|e| DavError::from_afc(&e))
        })
    }

    fn rename<'a>(&'a self, from: &'a str, to: &'a str) -> BoxFuture<'a, Result<(), DavError>> {
        Box::pin(async move {
            let mut afc = self.afc.lock().await;
            afc.rename(from, to)
                .await
                .map_err(|e| DavError::from_afc(&e))
        })
    }

    fn copy_entry<'a>(&'a self, from: &'a str, to: &'a str) -> BoxFuture<'a, Result<(), DavError>> {
        Box::pin(async move {
            let mut afc = self.afc.lock().await;
            let mut stack = vec![(from.to_string(), to.to_string())];
            while let Some((src, dst)) = stack.pop() {
                let info = afc
                    .stat_info(&src)
                    .await
                    .map_err(|e| DavError::from_afc(&e))?;
                let st = stat_from_afc(&info);
                if st.is_dir {
                    match afc.make_dir(&dst).await {
                        Ok(()) | Err(AfcError::Status(AfcStatusCode::ObjectExists)) => {}
                        Err(err) => return Err(DavError::from_afc(&err)),
                    }
                    let entries = afc
                        .list_dir(&src)
                        .await
                        .map_err(|e| DavError::from_afc(&e))?;
                    for name in entries {
                        if name.is_empty() || name == "." || name == ".." {
                            continue;
                        }
                        stack.push((join_afc_child(&src, &name), join_afc_child(&dst, &name)));
                    }
                } else if st.is_regular {
                    copy_afc_file(&mut afc, &src, &dst, st.size).await?;
                } else {
                    return Err(DavError::Forbidden);
                }
            }
            Ok(())
        })
    }
}

async fn copy_afc_file<S>(
    afc: &mut AfcClient<S>,
    src: &str,
    dst: &str,
    size: u64,
) -> Result<(), DavError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let src_fd = afc
        .open_file(src, AfcClient::<S>::FILE_MODE_READ_ONLY)
        .await
        .map_err(|e| DavError::from_afc(&e))?;
    let dst_fd = match afc
        .open_file(dst, AfcClient::<S>::FILE_MODE_WRITE_ONLY_CREATE_TRUNC)
        .await
    {
        Ok(fd) => fd,
        Err(err) => {
            let _ = afc.close_file(src_fd).await;
            return Err(DavError::from_afc(&err));
        }
    };

    let mut result = Ok(());
    let mut offset = 0u64;
    let mut remaining = size;
    while remaining > 0 {
        let to_read = remaining.min(MAX_CHUNK_SIZE as u64);
        match afc.pread(src_fd, to_read, offset).await {
            Ok(chunk) if chunk.is_empty() => break,
            Ok(chunk) => {
                if let Err(err) = afc.pwrite_chunked(dst_fd, &chunk, offset, 65_536).await {
                    result = Err(DavError::from_afc(&err));
                    break;
                }
                let len = chunk.len() as u64;
                offset = offset.saturating_add(len);
                remaining = remaining.saturating_sub(len);
            }
            Err(err) => {
                result = Err(DavError::from_afc(&err));
                break;
            }
        }
    }

    let close_dst = afc.close_file(dst_fd).await;
    let close_src = afc.close_file(src_fd).await;
    result?;
    close_dst.map_err(|e| DavError::from_afc(&e))?;
    close_src.map_err(|e| DavError::from_afc(&e))?;
    Ok(())
}

struct BodyAsyncRead {
    stream: BodyDataStream,
    current: Bytes,
    pos: usize,
}

impl BodyAsyncRead {
    fn new(stream: BodyDataStream) -> Self {
        Self {
            stream,
            current: Bytes::new(),
            pos: 0,
        }
    }
}

impl AsyncRead for BodyAsyncRead {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        loop {
            if self.pos < self.current.len() {
                let remaining = &self.current[self.pos..];
                let to_copy = remaining.len().min(buf.remaining());
                buf.put_slice(&remaining[..to_copy]);
                self.pos += to_copy;
                return Poll::Ready(Ok(()));
            }
            match Pin::new(&mut self.stream).poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    self.current = chunk;
                    self.pos = 0;
                }
                Poll::Ready(Some(Err(err))) => {
                    return Poll::Ready(Err(std::io::Error::other(err)));
                }
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

#[derive(Clone)]
struct WebdavState {
    backend: Arc<dyn DavBackend>,
    root: String,
    readonly: bool,
    device_id: String,
    port: u16,
}

pub(super) async fn run<S>(afc: AfcClient<S>, udid: String, prepared: PreparedWebdav) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let listener =
        tokio::net::TcpListener::bind(SocketAddr::new(prepared.addr, prepared.port)).await?;
    let local_addr = listener.local_addr()?;
    let boundary = (prepared.build_boundary)(local_addr);

    let state = WebdavState {
        backend: Arc::new(AfcDavBackend::new(afc)),
        root: prepared.root.clone(),
        readonly: prepared.readonly,
        device_id: udid,
        port: local_addr.port(),
    };
    let router = build_router(state, prepared.access, boundary);
    let url = format!("http://{local_addr}/");
    crate::output::write_error_line(format_args!(
        "WebDAV server serving {} at {url} (readonly={}). Press Ctrl-C to stop.",
        ios_core::redaction::diagnostic_id(&prepared.root),
        prepared.readonly
    ))?;
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

fn build_router(
    state: WebdavState,
    access: crate::access::AccessControl,
    boundary: crate::access::HttpBoundary,
) -> Router {
    let protected = Router::new()
        .route("/", any(handle_webdav))
        .route("/*path", any(handle_webdav))
        .fallback(handle_webdav)
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(
            state,
            require_connect_permission,
        ))
        .layer(axum::middleware::from_fn_with_state(
            crate::access::Admission::manager(access),
            crate::access::admission,
        ));
    boundary.protect(protected, crate::http_diagnostics::ErrorShape::Manager)
}

async fn require_connect_permission(
    State(state): State<WebdavState>,
    request: Request,
    next: Next,
) -> Response {
    let head = request.method().as_str() == "HEAD";
    let Some(principal) = request.extensions().get::<crate::access::Principal>() else {
        return crate::access::denied_for(
            crate::http_diagnostics::ErrorShape::Manager,
            StatusCode::UNAUTHORIZED,
            head,
        );
    };
    if principal
        .require(
            crate::access::Permission::Connect,
            Some(&state.device_id),
            Some(state.port),
        )
        .is_err()
    {
        return crate::access::denied_for(
            crate::http_diagnostics::ErrorShape::Manager,
            StatusCode::FORBIDDEN,
            head,
        );
    }
    next.run(request).await
}

async fn handle_webdav(State(state): State<WebdavState>, request: Request) -> Response {
    let method = request.method().as_str().to_owned();
    let raw_path = request.uri().path().to_owned();
    let dav_path = match normalize_dav_path(&raw_path) {
        Ok(path) => path,
        Err(status) => return status.into_response(),
    };
    let afc_path = join_root(&state.root, &dav_path);

    match method.as_str() {
        "OPTIONS" => handle_options(state.readonly),
        "PROPFIND" => handle_propfind(&state, &dav_path, &afc_path, request.headers()).await,
        "PROPPATCH" => handle_proppatch(&state, &dav_path, &afc_path).await,
        "GET" => handle_get(&state, &afc_path, false).await,
        "HEAD" => handle_get(&state, &afc_path, true).await,
        "PUT" => {
            if state.readonly {
                return StatusCode::FORBIDDEN.into_response();
            }
            handle_put(&state, &afc_path, request.into_body()).await
        }
        "MKCOL" => {
            if state.readonly {
                return StatusCode::FORBIDDEN.into_response();
            }
            handle_mkcol(&state, &afc_path).await
        }
        "DELETE" => {
            if state.readonly {
                return StatusCode::FORBIDDEN.into_response();
            }
            handle_delete(&state, &dav_path, &afc_path).await
        }
        "MOVE" => {
            if state.readonly {
                return StatusCode::FORBIDDEN.into_response();
            }
            handle_move_or_copy(&state, &dav_path, &afc_path, request.headers(), false).await
        }
        "COPY" => {
            if state.readonly {
                return StatusCode::FORBIDDEN.into_response();
            }
            handle_move_or_copy(&state, &dav_path, &afc_path, request.headers(), true).await
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

fn handle_options(readonly: bool) -> Response {
    let allow = if readonly {
        ALLOW_READ_ONLY
    } else {
        ALLOW_READ_WRITE
    };
    let mut response = StatusCode::OK.into_response();
    response
        .headers_mut()
        .insert("dav", HeaderValue::from_static("1, 2"));
    response
        .headers_mut()
        .insert("ms-author-via", HeaderValue::from_static("DAV"));
    response
        .headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static(allow));
    response
}

async fn handle_propfind(
    state: &WebdavState,
    dav_path: &str,
    afc_path: &str,
    headers: &HeaderMap,
) -> Response {
    let depth = match single_header(headers, "depth") {
        None => 1u8,
        Some("0") => 0u8,
        Some("1") => 1u8,
        Some("infinity") => return StatusCode::FORBIDDEN.into_response(),
        Some(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let base_stat = match state.backend.stat(afc_path).await {
        Ok(st) => st,
        Err(err) => return err.status_code().into_response(),
    };

    let mut responses = String::new();
    append_propfind_entry(&mut responses, dav_path, &base_stat);

    if depth == 1 && base_stat.is_dir {
        match state.backend.list_dir(afc_path).await {
            Ok(names) => {
                for name in names {
                    if name.is_empty() || name == "." || name == ".." {
                        continue;
                    }
                    let child_dav = join_afc_child(dav_path, &name);
                    let child_afc = join_afc_child(afc_path, &name);
                    if let Ok(child_stat) = state.backend.stat(&child_afc).await {
                        append_propfind_entry(&mut responses, &child_dav, &child_stat);
                    }
                }
            }
            Err(err) => return err.status_code().into_response(),
        }
    }

    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <D:multistatus xmlns:D=\"DAV:\">{responses}</D:multistatus>"
    );
    xml_multistatus_response(xml)
}

async fn handle_proppatch(state: &WebdavState, dav_path: &str, afc_path: &str) -> Response {
    let st = match state.backend.stat(afc_path).await {
        Ok(st) => st,
        Err(err) => return err.status_code().into_response(),
    };
    let href = xml_escape(&encode_dav_href(dav_path, st.is_dir));
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <D:multistatus xmlns:D=\"DAV:\">\
         <D:response>\
         <D:href>{href}</D:href>\
         <D:propstat><D:prop/><D:status>HTTP/1.1 200 OK</D:status></D:propstat>\
         </D:response>\
         </D:multistatus>"
    );
    xml_multistatus_response(xml)
}

async fn handle_get(state: &WebdavState, afc_path: &str, head_only: bool) -> Response {
    let st = match state.backend.stat(afc_path).await {
        Ok(st) => st,
        Err(err) => return err.status_code().into_response(),
    };
    if st.is_dir {
        let mut response = StatusCode::OK.into_response();
        response
            .headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
        if let Some(date) = st.mtime_secs.and_then(format_http_date) {
            if let Ok(value) = HeaderValue::from_str(&date) {
                response.headers_mut().insert(header::LAST_MODIFIED, value);
            }
        }
        return response;
    }
    if !st.is_regular {
        return StatusCode::FORBIDDEN.into_response();
    }

    let body = if head_only {
        Body::empty()
    } else {
        match state
            .backend
            .read_stream(afc_path.to_string(), st.size)
            .await
        {
            Ok(body) => body,
            Err(err) => return err.status_code().into_response(),
        }
    };

    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    if let Ok(len) = HeaderValue::from_str(&st.size.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, len);
    }
    if let Some(date) = st.mtime_secs.and_then(format_http_date) {
        if let Ok(value) = HeaderValue::from_str(&date) {
            response.headers_mut().insert(header::LAST_MODIFIED, value);
        }
    }
    response
}

async fn handle_put(state: &WebdavState, afc_path: &str, body: Body) -> Response {
    let existed = match state.backend.stat(afc_path).await {
        Ok(st) => {
            if st.is_dir || !st.is_regular {
                return StatusCode::METHOD_NOT_ALLOWED.into_response();
            }
            true
        }
        Err(DavError::NotFound) => false,
        Err(err) => return err.status_code().into_response(),
    };
    if let Err(err) = state.backend.write_stream(afc_path, body).await {
        return err.status_code().into_response();
    }
    if existed {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::CREATED.into_response()
    }
}

async fn handle_mkcol(state: &WebdavState, afc_path: &str) -> Response {
    match state.backend.stat(afc_path).await {
        Ok(_) => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
        Err(DavError::NotFound) => {}
        Err(err) => return err.status_code().into_response(),
    }
    let parent = parent_path(afc_path);
    match state.backend.stat(&parent).await {
        Ok(st) if st.is_dir => {}
        Ok(_) | Err(DavError::NotFound) => return StatusCode::CONFLICT.into_response(),
        Err(err) => return err.status_code().into_response(),
    }
    match state.backend.make_dir(afc_path).await {
        Ok(()) => StatusCode::CREATED.into_response(),
        Err(err) => err.status_code().into_response(),
    }
}

async fn handle_delete(state: &WebdavState, dav_path: &str, afc_path: &str) -> Response {
    if dav_path == "/" {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Err(err) = state.backend.stat(afc_path).await {
        return err.status_code().into_response();
    }
    match state.backend.remove_all(afc_path).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => err.status_code().into_response(),
    }
}

async fn handle_move_or_copy(
    state: &WebdavState,
    src_dav: &str,
    src_afc: &str,
    headers: &HeaderMap,
    is_copy: bool,
) -> Response {
    let (dst_dav, overwrite) = match parse_destination(headers) {
        Ok(parsed) => parsed,
        Err(status) => return status.into_response(),
    };
    if src_dav == dst_dav || is_strict_descendant(src_dav, &dst_dav) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let dst_afc = join_root(&state.root, &dst_dav);
    if let Err(err) = state.backend.stat(src_afc).await {
        return err.status_code().into_response();
    }
    let dst_parent = parent_path(&dst_afc);
    match state.backend.stat(&dst_parent).await {
        Ok(st) if st.is_dir => {}
        Ok(_) | Err(DavError::NotFound) => return StatusCode::CONFLICT.into_response(),
        Err(err) => return err.status_code().into_response(),
    }
    let dst_exists = match state.backend.stat(&dst_afc).await {
        Ok(_) => true,
        Err(DavError::NotFound) => false,
        Err(err) => return err.status_code().into_response(),
    };
    if dst_exists && !overwrite {
        return StatusCode::PRECONDITION_FAILED.into_response();
    }
    if dst_exists {
        if let Err(err) = state.backend.remove_all(&dst_afc).await {
            return err.status_code().into_response();
        }
    }
    let op_result = if is_copy {
        state.backend.copy_entry(src_afc, &dst_afc).await
    } else {
        state.backend.rename(src_afc, &dst_afc).await
    };
    if let Err(err) = op_result {
        return err.status_code().into_response();
    }
    if dst_exists {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::CREATED.into_response()
    }
}

fn xml_multistatus_response(xml: String) -> Response {
    let mut response = Response::new(Body::from(xml));
    *response.status_mut() = StatusCode::MULTI_STATUS;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    response
}

fn append_propfind_entry(out: &mut String, dav_path: &str, st: &DavEntryStat) {
    let href = xml_escape(&encode_dav_href(dav_path, st.is_dir));
    let name = if dav_path == "/" {
        "/"
    } else {
        dav_path.rsplit('/').next().unwrap_or(dav_path)
    };
    let display_name = xml_escape(name);
    let resource_type = if st.is_dir { "<D:collection/>" } else { "" };
    out.push_str("<D:response><D:href>");
    out.push_str(&href);
    out.push_str("</D:href><D:propstat><D:prop><D:displayname>");
    out.push_str(&display_name);
    out.push_str("</D:displayname><D:resourcetype>");
    out.push_str(resource_type);
    out.push_str("</D:resourcetype>");
    if !st.is_dir {
        out.push_str("<D:getcontentlength>");
        out.push_str(&st.size.to_string());
        out.push_str("</D:getcontentlength>");
    }
    if let Some(date) = st.mtime_secs.and_then(format_http_date) {
        out.push_str("<D:getlastmodified>");
        out.push_str(&xml_escape(&date));
        out.push_str("</D:getlastmodified>");
    }
    out.push_str("</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>");
}

fn stat_from_afc(info: &ios_core::afc::AfcFileInfo) -> DavEntryStat {
    let is_dir = matches!(info.file_type.as_deref(), Some("S_IFDIR"));
    let is_regular = matches!(info.file_type.as_deref(), Some("S_IFREG"));
    let mtime_secs = info
        .raw
        .get("st_mtime")
        .and_then(|s| s.parse::<i128>().ok())
        .and_then(|ns| i64::try_from(ns.div_euclid(1_000_000_000)).ok());
    DavEntryStat {
        is_dir,
        is_regular,
        size: info.size.unwrap_or(0),
        mtime_secs,
    }
}

fn format_http_date(unix_secs: i64) -> Option<String> {
    let dt = chrono::DateTime::<chrono::Utc>::from_timestamp(unix_secs, 0)?;
    Some(dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string())
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn encode_dav_href(path: &str, is_dir: bool) -> String {
    if path == "/" {
        return "/".to_string();
    }
    let mut out = String::new();
    for segment in path.split('/').filter(|s| !s.is_empty()) {
        out.push('/');
        for &byte in segment.as_bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                out.push(byte as char);
            } else {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    if out.is_empty() || is_dir {
        out.push('/');
    }
    out
}

fn normalize_dav_path(raw: &str) -> Result<String, StatusCode> {
    if !raw.starts_with('/') {
        return Err(StatusCode::BAD_REQUEST);
    }
    let decoded_bytes = percent_decode(raw.as_bytes()).map_err(|_| StatusCode::BAD_REQUEST)?;
    if decoded_bytes.iter().any(|&b| b == 0 || b == b'\\') {
        return Err(StatusCode::BAD_REQUEST);
    }
    let decoded = std::str::from_utf8(&decoded_bytes).map_err(|_| StatusCode::BAD_REQUEST)?;
    let mut segments = Vec::new();
    for segment in decoded.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(StatusCode::FORBIDDEN);
        }
        segments.push(segment);
    }
    if segments.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(format!("/{}", segments.join("/")))
    }
}

fn percent_decode(bytes: &[u8]) -> Result<Vec<u8>, ()> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(());
            }
            let hi = hex_nibble(bytes[i + 1]).ok_or(())?;
            let lo = hex_nibble(bytes[i + 2]).ok_or(())?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_destination(headers: &HeaderMap) -> Result<(String, bool), StatusCode> {
    let overwrite = match single_header(headers, "overwrite") {
        None | Some("T") => true,
        Some("F") => false,
        Some(_) => return Err(StatusCode::BAD_REQUEST),
    };
    let raw_dest = single_header(headers, "destination").ok_or(StatusCode::BAD_REQUEST)?;
    if raw_dest.contains('#') || raw_dest.contains('?') {
        return Err(StatusCode::BAD_REQUEST);
    }
    let path_part = if raw_dest.starts_with('/') {
        raw_dest.to_string()
    } else if raw_dest.starts_with("http://") || raw_dest.starts_with("https://") {
        let uri: axum::http::Uri = raw_dest.parse().map_err(|_| StatusCode::BAD_REQUEST)?;
        let scheme = uri.scheme_str().ok_or(StatusCode::BAD_REQUEST)?;
        if scheme != "http" {
            return Err(StatusCode::FORBIDDEN);
        }
        let dest_auth = uri.authority().ok_or(StatusCode::BAD_REQUEST)?;
        if dest_auth.as_str().contains('@') {
            return Err(StatusCode::FORBIDDEN);
        }
        let req_host = single_header(headers, "host").ok_or(StatusCode::BAD_REQUEST)?;
        let (dest_h, dest_p) =
            split_host_port(dest_auth.as_str(), 80).ok_or(StatusCode::BAD_REQUEST)?;
        let (req_h, req_p) = split_host_port(req_host, 80).ok_or(StatusCode::BAD_REQUEST)?;
        if !dest_h.eq_ignore_ascii_case(&req_h) || dest_p != req_p {
            return Err(StatusCode::FORBIDDEN);
        }
        uri.path().to_string()
    } else {
        return Err(StatusCode::BAD_REQUEST);
    };
    Ok((normalize_dav_path(&path_part)?, overwrite))
}

fn split_host_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    if authority.starts_with('[') {
        let (host, rest) = authority.split_once(']')?;
        let port = if rest.is_empty() {
            default_port
        } else {
            rest.strip_prefix(':')?.parse::<u16>().ok()?
        };
        if port == 0 {
            return None;
        }
        Some((format!("{host}]"), port))
    } else if let Some((host, port_str)) = authority.split_once(':') {
        let port = port_str.parse::<u16>().ok()?;
        if host.is_empty() || port == 0 {
            return None;
        }
        Some((host.to_string(), port))
    } else if authority.is_empty() {
        None
    } else {
        Some((authority.to_string(), default_port))
    }
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    Some(first)
}

fn join_root(root: &str, dav_path: &str) -> String {
    if root == "/" {
        dav_path.to_string()
    } else if dav_path == "/" {
        root.to_string()
    } else {
        format!("{root}{dav_path}")
    }
}

fn join_afc_child(base: &str, name: &str) -> String {
    if base == "/" {
        format!("/{name}")
    } else {
        format!("{}/{}", base.trim_end_matches('/'), name)
    }
}

fn parent_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => trimmed[..idx].to_string(),
    }
}

fn is_strict_descendant(parent: &str, candidate: &str) -> bool {
    if parent == "/" {
        candidate != "/"
    } else {
        candidate.starts_with(&format!("{parent}/"))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use tokio::io::AsyncReadExt;

    use super::*;

    #[derive(Clone)]
    enum MemNode {
        Dir { mtime: i64 },
        File { data: Vec<u8>, mtime: i64 },
        Special { mtime: i64 },
    }

    struct MemoryDavBackend {
        nodes: Arc<Mutex<BTreeMap<String, MemNode>>>,
    }

    impl MemoryDavBackend {
        fn new() -> Self {
            let mut map = BTreeMap::new();
            map.insert(
                "/".to_string(),
                MemNode::Dir {
                    mtime: 1_700_000_000,
                },
            );
            Self {
                nodes: Arc::new(Mutex::new(map)),
            }
        }
    }

    impl DavBackend for MemoryDavBackend {
        fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<DavEntryStat, DavError>> {
            Box::pin(async move {
                let nodes = self.nodes.lock().await;
                match nodes.get(path) {
                    Some(MemNode::Dir { mtime }) => Ok(DavEntryStat {
                        is_dir: true,
                        is_regular: false,
                        size: 0,
                        mtime_secs: Some(*mtime),
                    }),
                    Some(MemNode::File { data, mtime }) => Ok(DavEntryStat {
                        is_dir: false,
                        is_regular: true,
                        size: data.len() as u64,
                        mtime_secs: Some(*mtime),
                    }),
                    Some(MemNode::Special { mtime }) => Ok(DavEntryStat {
                        is_dir: false,
                        is_regular: false,
                        size: 0,
                        mtime_secs: Some(*mtime),
                    }),
                    None => Err(DavError::NotFound),
                }
            })
        }

        fn list_dir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Vec<String>, DavError>> {
            Box::pin(async move {
                let nodes = self.nodes.lock().await;
                if !matches!(nodes.get(path), Some(MemNode::Dir { .. })) {
                    return Err(DavError::NotFound);
                }
                let prefix = if path == "/" {
                    "/".to_string()
                } else {
                    format!("{path}/")
                };
                let mut children = Vec::new();
                for key in nodes.keys() {
                    if let Some(rest) = key.strip_prefix(&prefix) {
                        if !rest.is_empty() && !rest.contains('/') {
                            children.push(rest.to_string());
                        }
                    }
                }
                children.sort();
                Ok(children)
            })
        }

        fn read_stream(
            &self,
            path: String,
            size: u64,
        ) -> BoxFuture<'static, Result<Body, DavError>> {
            let nodes = Arc::clone(&self.nodes);
            Box::pin(async move {
                let data = {
                    let map = nodes.lock().await;
                    match map.get(&path) {
                        Some(MemNode::File { data, .. }) => data.clone(),
                        _ => return Err(DavError::NotFound),
                    }
                };
                let bounded = data.len().min(size as usize);
                let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
                tokio::spawn(async move {
                    for chunk in data[..bounded].chunks(MAX_CHUNK_SIZE) {
                        if tx.send(Ok(Bytes::copy_from_slice(chunk))).await.is_err() {
                            break;
                        }
                    }
                });
                Ok(Body::from_stream(ReceiverStream::new(rx)))
            })
        }

        fn write_stream<'a>(
            &'a self,
            path: &'a str,
            body: Body,
        ) -> BoxFuture<'a, Result<(), DavError>> {
            Box::pin(async move {
                let mut reader = BodyAsyncRead::new(body.into_data_stream());
                let mut data = Vec::new();
                reader
                    .read_to_end(&mut data)
                    .await
                    .map_err(|_| DavError::Internal)?;
                let mut map = self.nodes.lock().await;
                map.insert(
                    path.to_string(),
                    MemNode::File {
                        data,
                        mtime: 1_700_000_001,
                    },
                );
                Ok(())
            })
        }

        fn make_dir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), DavError>> {
            Box::pin(async move {
                let mut map = self.nodes.lock().await;
                if map.contains_key(path) {
                    return Err(DavError::AlreadyExists);
                }
                map.insert(
                    path.to_string(),
                    MemNode::Dir {
                        mtime: 1_700_000_002,
                    },
                );
                Ok(())
            })
        }

        fn remove_all<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), DavError>> {
            Box::pin(async move {
                let mut map = self.nodes.lock().await;
                if !map.contains_key(path) {
                    return Err(DavError::NotFound);
                }
                let prefix = format!("{path}/");
                map.retain(|k, _| k != path && !k.starts_with(&prefix));
                Ok(())
            })
        }

        fn rename<'a>(&'a self, from: &'a str, to: &'a str) -> BoxFuture<'a, Result<(), DavError>> {
            Box::pin(async move {
                let mut map = self.nodes.lock().await;
                if !map.contains_key(from) {
                    return Err(DavError::NotFound);
                }
                let prefix = format!("{from}/");
                let moved: Vec<(String, MemNode)> = map
                    .iter()
                    .filter(|(k, _)| k.as_str() == from || k.starts_with(&prefix))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                for (k, _) in &moved {
                    map.remove(k);
                }
                for (k, v) in moved {
                    let new_key = if k == from {
                        to.to_string()
                    } else {
                        format!("{to}{}", &k[from.len()..])
                    };
                    map.insert(new_key, v);
                }
                Ok(())
            })
        }

        fn copy_entry<'a>(
            &'a self,
            from: &'a str,
            to: &'a str,
        ) -> BoxFuture<'a, Result<(), DavError>> {
            Box::pin(async move {
                let mut map = self.nodes.lock().await;
                if !map.contains_key(from) {
                    return Err(DavError::NotFound);
                }
                let prefix = format!("{from}/");
                let copied: Vec<(String, MemNode)> = map
                    .iter()
                    .filter(|(k, _)| k.as_str() == from || k.starts_with(&prefix))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                for (k, v) in copied {
                    let new_key = if k == from {
                        to.to_string()
                    } else {
                        format!("{to}{}", &k[from.len()..])
                    };
                    map.insert(new_key, v);
                }
                Ok(())
            })
        }
    }

    #[test]
    fn xml_escape_and_href_encoding_protect_special_characters() {
        assert_eq!(
            xml_escape(r#"<a & "b" 'c'>"#),
            "&lt;a &amp; &quot;b&quot; &apos;c&apos;&gt;"
        );
        assert_eq!(encode_dav_href("/", true), "/");
        assert_eq!(
            encode_dav_href("/dir/a & b.txt", false),
            "/dir/a%20%26%20b.txt"
        );
        assert_eq!(encode_dav_href("/my dir", true), "/my%20dir/");
    }

    #[test]
    fn normalize_dav_path_rejects_traversal_and_malformed_paths() {
        assert_eq!(normalize_dav_path("/").unwrap(), "/");
        assert_eq!(normalize_dav_path("//a/./b/").unwrap(), "/a/b");
        assert_eq!(
            normalize_dav_path("/hello%20world").unwrap(),
            "/hello world"
        );
        assert_eq!(normalize_dav_path("/a/../b"), Err(StatusCode::FORBIDDEN));
        assert_eq!(
            normalize_dav_path("/%2e%2e/etc/passwd"),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            normalize_dav_path("/foo%5cbar"),
            Err(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            normalize_dav_path("/foo%00bar"),
            Err(StatusCode::BAD_REQUEST)
        );
        assert_eq!(normalize_dav_path("relative"), Err(StatusCode::BAD_REQUEST));
        assert_eq!(normalize_dav_path("/bad%2"), Err(StatusCode::BAD_REQUEST));
    }

    #[test]
    fn parse_destination_rejects_cross_host_scheme_userinfo_and_traversal() {
        let headers_with = |host: &str, dest: &str, overwrite: Option<&str>| {
            let mut h = HeaderMap::new();
            h.insert(header::HOST, host.parse().unwrap());
            h.insert("destination", dest.parse().unwrap());
            if let Some(ov) = overwrite {
                h.insert("overwrite", ov.parse().unwrap());
            }
            h
        };
        assert_eq!(
            parse_destination(&headers_with(
                "127.0.0.1:8080",
                "http://127.0.0.1:8080/new%20name.txt",
                Some("F"),
            ))
            .unwrap(),
            ("/new name.txt".to_string(), false)
        );
        assert_eq!(
            parse_destination(&headers_with("127.0.0.1:8080", "/dest", None)).unwrap(),
            ("/dest".to_string(), true)
        );
        assert_eq!(
            parse_destination(&headers_with(
                "127.0.0.1:8080",
                "http://evil.invalid:8080/dest",
                None,
            )),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            parse_destination(&headers_with(
                "127.0.0.1:8080",
                "http://127.0.0.1:9999/dest",
                None,
            )),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            parse_destination(&headers_with(
                "127.0.0.1:8080",
                "https://127.0.0.1:8080/dest",
                None,
            )),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            parse_destination(&headers_with(
                "127.0.0.1:8080",
                "http://user@127.0.0.1:8080/dest",
                None,
            )),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            parse_destination(&headers_with(
                "127.0.0.1:8080",
                "http://127.0.0.1:8080/../secret",
                None,
            )),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            parse_destination(&headers_with("127.0.0.1:8080", "ftp://127.0.0.1/a", None)),
            Err(StatusCode::BAD_REQUEST)
        );
    }

    #[tokio::test]
    async fn webdav_router_handles_full_protocol_and_security_boundaries() {
        let backend = Arc::new(MemoryDavBackend::new());
        backend.nodes.lock().await.insert(
            "/fifo".to_string(),
            MemNode::Special {
                mtime: 1_700_000_000,
            },
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let boundary = crate::access::HttpBoundaryArgs::default()
            .validate()
            .unwrap()
            .for_listener(addr);
        let state = WebdavState {
            backend: backend.clone(),
            root: "/".to_string(),
            readonly: false,
            device_id: "synthetic-device".to_string(),
            port: addr.port(),
        };
        let router = build_router(
            state,
            crate::access::AccessControl::trusted_test_local(),
            boundary,
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let base = format!("http://{addr}");

        // OPTIONS
        let opt = client
            .request(reqwest::Method::OPTIONS, format!("{base}/"))
            .send()
            .await
            .unwrap();
        assert_eq!(opt.status(), StatusCode::OK);
        assert_eq!(opt.headers()["dav"], "1, 2");
        assert!(opt.headers()["allow"]
            .to_str()
            .unwrap()
            .contains("PROPFIND"));

        // MKCOL
        let mk = client
            .request(
                reqwest::Method::from_bytes(b"MKCOL").unwrap(),
                format!("{base}/dir"),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(mk.status(), StatusCode::CREATED);
        let mk_dup = client
            .request(
                reqwest::Method::from_bytes(b"MKCOL").unwrap(),
                format!("{base}/dir"),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(mk_dup.status(), StatusCode::METHOD_NOT_ALLOWED);
        let mk_orphan = client
            .request(
                reqwest::Method::from_bytes(b"MKCOL").unwrap(),
                format!("{base}/missing/sub"),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(mk_orphan.status(), StatusCode::CONFLICT);

        // PUT with XML-special filename
        let special_url = format!("{base}/dir/a%20%26%20%3Cb%3E.txt");
        let put1 = client.put(&special_url).body("hello").send().await.unwrap();
        assert_eq!(put1.status(), StatusCode::CREATED);
        let put2 = client
            .put(&special_url)
            .body("hello world")
            .send()
            .await
            .unwrap();
        assert_eq!(put2.status(), StatusCode::NO_CONTENT);

        // PROPFIND Depth 0, 1, infinity
        let propfind = reqwest::Method::from_bytes(b"PROPFIND").unwrap();
        let pf0 = client
            .request(propfind.clone(), format!("{base}/dir"))
            .header("Depth", "0")
            .send()
            .await
            .unwrap();
        assert_eq!(pf0.status(), StatusCode::MULTI_STATUS);
        let pf0_text = pf0.text().await.unwrap();
        assert!(pf0_text.contains("<D:collection/>"));
        assert!(!pf0_text.contains("&lt;b&gt;"));

        let pf1 = client
            .request(propfind.clone(), format!("{base}/dir"))
            .header("Depth", "1")
            .send()
            .await
            .unwrap();
        assert_eq!(pf1.status(), StatusCode::MULTI_STATUS);
        let pf1_text = pf1.text().await.unwrap();
        assert!(pf1_text.contains("a &amp; &lt;b&gt;.txt"));
        assert!(pf1_text.contains("<D:getcontentlength>11</D:getcontentlength>"));
        assert!(pf1_text.contains("GMT</D:getlastmodified>"));

        let pfi = client
            .request(propfind, format!("{base}/dir"))
            .header("Depth", "infinity")
            .send()
            .await
            .unwrap();
        assert_eq!(pfi.status(), StatusCode::FORBIDDEN);

        // PROPPATCH stub
        let pp = client
            .request(
                reqwest::Method::from_bytes(b"PROPPATCH").unwrap(),
                &special_url,
            )
            .send()
            .await
            .unwrap();
        assert_eq!(pp.status(), StatusCode::MULTI_STATUS);
        assert!(pp.text().await.unwrap().contains("HTTP/1.1 200 OK"));

        // GET / HEAD / special file 403
        let head = client.head(&special_url).send().await.unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(head.headers()["content-length"], "11");
        assert!(head.headers().contains_key("last-modified"));
        let get = client.get(&special_url).send().await.unwrap();
        assert_eq!(get.status(), StatusCode::OK);
        assert_eq!(get.text().await.unwrap(), "hello world");
        let fifo = client.get(format!("{base}/fifo")).send().await.unwrap();
        assert_eq!(fifo.status(), StatusCode::FORBIDDEN);

        // Multi-chunk GET (> 4 MiB)
        let big_payload = vec![0x5a_u8; MAX_CHUNK_SIZE + 123];
        backend.nodes.lock().await.insert(
            "/big.bin".to_string(),
            MemNode::File {
                data: big_payload.clone(),
                mtime: 1_700_000_005,
            },
        );
        let big = client
            .get(format!("{base}/big.bin"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(big.as_ref(), big_payload.as_slice());

        // COPY & MOVE + cross-host Destination rejection + self/descendant rejection
        let copy_method = reqwest::Method::from_bytes(b"COPY").unwrap();
        let move_method = reqwest::Method::from_bytes(b"MOVE").unwrap();
        let copy_ok = client
            .request(copy_method.clone(), &special_url)
            .header("Destination", format!("{base}/dir/copied.txt"))
            .send()
            .await
            .unwrap();
        assert_eq!(copy_ok.status(), StatusCode::CREATED);
        let copy_no_ow = client
            .request(copy_method.clone(), &special_url)
            .header("Destination", format!("{base}/dir/copied.txt"))
            .header("Overwrite", "F")
            .send()
            .await
            .unwrap();
        assert_eq!(copy_no_ow.status(), StatusCode::PRECONDITION_FAILED);
        let copy_cross = client
            .request(copy_method, &special_url)
            .header("Destination", "http://evil.invalid:8080/copied.txt")
            .send()
            .await
            .unwrap();
        assert_eq!(copy_cross.status(), StatusCode::FORBIDDEN);

        let move_desc = client
            .request(move_method.clone(), format!("{base}/dir"))
            .header("Destination", format!("{base}/dir/sub"))
            .send()
            .await
            .unwrap();
        assert_eq!(move_desc.status(), StatusCode::FORBIDDEN);

        let move_ok = client
            .request(move_method, format!("{base}/dir/copied.txt"))
            .header("Destination", format!("{base}/moved.txt"))
            .send()
            .await
            .unwrap();
        assert_eq!(move_ok.status(), StatusCode::CREATED);
        assert_eq!(
            client
                .get(format!("{base}/moved.txt"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "hello world"
        );

        // DELETE
        assert_eq!(
            client
                .delete(format!("{base}/"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            client
                .delete(format!("{base}/dir"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            client
                .delete(format!("{base}/dir"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );

        // Bad Host header rejected by HttpBoundary.
        let bad_host = client
            .get(format!("{base}/moved.txt"))
            .header("host", "evil.invalid:8080")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_host.status(), StatusCode::FORBIDDEN);

        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn webdav_readonly_rejects_mutating_methods() {
        let backend = Arc::new(MemoryDavBackend::new());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let boundary = crate::access::HttpBoundaryArgs::default()
            .validate()
            .unwrap()
            .for_listener(addr);
        let state = WebdavState {
            backend,
            root: "/".to_string(),
            readonly: true,
            device_id: "synthetic-device".to_string(),
            port: addr.port(),
        };
        let router = build_router(
            state,
            crate::access::AccessControl::trusted_test_local(),
            boundary,
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let base = format!("http://{addr}");

        let opt = client
            .request(reqwest::Method::OPTIONS, format!("{base}/"))
            .send()
            .await
            .unwrap();
        assert_eq!(opt.headers()["allow"], ALLOW_READ_ONLY);
        assert_eq!(
            client
                .put(format!("{base}/a"))
                .body("x")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            client
                .request(
                    reqwest::Method::from_bytes(b"MKCOL").unwrap(),
                    format!("{base}/d"),
                )
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            client
                .delete(format!("{base}/a"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );

        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn body_async_read_streams_multi_chunk_and_skips_empty_chunks() {
        let chunks = vec![
            Ok::<Bytes, std::io::Error>(Bytes::new()),
            Ok(Bytes::from_static(b"hello ")),
            Ok(Bytes::from_static(b"world!")),
        ];
        let body = Body::from_stream(tokio_stream::iter(chunks));
        let mut reader = BodyAsyncRead::new(body.into_data_stream());
        let mut out = vec![0u8; 4];
        let n1 = reader.read(&mut out).await.unwrap();
        assert_eq!(&out[..n1], b"hell");
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).await.unwrap();
        assert_eq!(&rest, b"o world!");
    }
}
