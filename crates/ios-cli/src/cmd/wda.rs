use anyhow::{Context, Result};
use ios_core::MuxClient;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

const DEFAULT_BASE_URL: &str = "http://127.0.0.1:8100";
const MAX_WDA_HEADER_BYTES: usize = 64 * 1024;
const MAX_WDA_BODY_BYTES: usize = 16 * 1024 * 1024;

#[derive(clap::Args)]
pub struct WdaCmd {
    #[arg(long, global = true, default_value = DEFAULT_BASE_URL)]
    pub base_url: String,
    #[arg(
        long,
        global = true,
        help = "Connect directly to a WDA device port over usbmux"
    )]
    pub device_port: Option<u16>,
    #[arg(long, global = true, default_value_t = 10)]
    pub timeout_secs: u64,
    #[command(subcommand)]
    sub: WdaSub,
}

#[derive(clap::Subcommand)]
enum WdaSub {
    /// GET /status from a running WDA endpoint
    Status,
    /// POST /session and print the returned session id/payload
    Session {
        #[arg(long)]
        bundle_id: Option<String>,
    },
    /// GET the XML source tree
    Source {
        #[arg(long)]
        session_id: Option<String>,
    },
    /// Capture a WDA screenshot and write PNG bytes
    Screenshot {
        output: String,
        #[arg(long)]
        session_id: Option<String>,
    },
    /// Find an element and print its id
    Find {
        session_id: String,
        using: String,
        value: String,
    },
    /// Click an element by id
    Click {
        session_id: String,
        element_id: String,
    },
    /// Press a WDA device button such as home, volumeUp, volumeDown, or lock
    PressButton {
        name: String,
        #[arg(long)]
        session_id: Option<String>,
    },
    /// Unlock through WDA
    Unlock {
        #[arg(long)]
        session_id: Option<String>,
    },
    /// Send text through WDA
    SendKeys { session_id: String, text: String },
    /// Swipe by screen coordinates
    Swipe {
        session_id: String,
        start_x: i64,
        start_y: i64,
        end_x: i64,
        end_y: i64,
        #[arg(long, default_value_t = 0.2)]
        duration: f64,
    },
}

impl WdaCmd {
    pub(crate) fn needs_default_udid(&self) -> bool {
        self.device_port.is_some()
    }

    pub async fn run(self, udid: Option<String>, json_output: bool) -> Result<()> {
        let client = match self.device_port {
            Some(device_port) => WdaHttpClient::new_device_port(
                udid.ok_or_else(|| anyhow::anyhow!("--udid is required with --device-port"))?,
                device_port,
                self.timeout_secs,
            ),
            None => WdaHttpClient::new_http(self.base_url, self.timeout_secs)?,
        };
        match self.sub {
            WdaSub::Status => print_json(client.get("/status").await?)?,
            WdaSub::Session { bundle_id } => {
                let payload = session_payload(bundle_id.as_deref());
                let response = client.post("/session", payload).await?;
                print_json(response)?;
            }
            WdaSub::Source { session_id } => {
                let resolved = match session_id {
                    Some(id) => Some(id),
                    None => resolve_active_session_id(&client).await,
                };
                let response = match resolved {
                    Some(id) => match client.get(&session_path(Some(&id), "source")).await {
                        Ok(resp) => resp,
                        Err(err) if is_wda_not_found(&err) => client.get("/source").await?,
                        Err(err) => return Err(err),
                    },
                    None => client.get("/source").await?,
                };
                if json_output {
                    print_json(response)?;
                } else if let Some(source) = response.get("value").and_then(Value::as_str) {
                    crate::output::outln!("{source}");
                } else {
                    print_json(response)?;
                }
            }
            WdaSub::Screenshot { output, session_id } => {
                let resolved = match session_id {
                    Some(id) => Some(id),
                    None => resolve_active_session_id(&client).await,
                };
                let response = match resolved {
                    Some(id) => match client.get(&session_path(Some(&id), "screenshot")).await {
                        Ok(resp) => resp,
                        Err(err) if is_wda_not_found(&err) => client.get("/screenshot").await?,
                        Err(err) => return Err(err),
                    },
                    None => client.get("/screenshot").await?,
                };
                let encoded = response
                    .get("value")
                    .and_then(Value::as_str)
                    .context("WDA response did not contain screenshot data")?;
                let data =
                    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, encoded)
                        .context("WDA screenshot was not valid base64")?;
                tokio::fs::write(&output, data).await?;
                if json_output {
                    crate::output::outln!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({ "output": output }))?
                    );
                } else {
                    crate::output::outln!("Wrote {output}");
                }
            }
            WdaSub::Find {
                session_id,
                using,
                value,
            } => {
                let response = client
                    .post(
                        &format!("/session/{session_id}/element"),
                        serde_json::json!({ "using": using, "value": value }),
                    )
                    .await?;
                if json_output {
                    print_json(response)?;
                } else {
                    crate::output::outln!(
                        "{}",
                        element_id(&response).context("WDA did not return an element id")?
                    );
                }
            }
            WdaSub::Click {
                session_id,
                element_id,
            } => {
                let response = client
                    .post(
                        &format!("/session/{session_id}/element/{element_id}/click"),
                        serde_json::json!({}),
                    )
                    .await?;
                print_json(response)?;
            }
            WdaSub::PressButton { name, session_id } => {
                let resolved = match session_id {
                    Some(id) => Some(id),
                    None => resolve_active_session_id(&client).await,
                };
                if resolved.is_none() && normalize_button_name(&name) != "home" {
                    anyhow::bail!(
                        "--session-id is required for non-home WDA buttons (and WDA /status did not report an active session)"
                    );
                }
                let response =
                    press_button_with_fallback(&client, &name, resolved.as_deref()).await?;
                print_json(response)?;
            }
            WdaSub::Unlock { session_id } => {
                let resolved = match session_id {
                    Some(id) => Some(id),
                    None => resolve_active_session_id(&client).await,
                };
                let response = unlock_with_fallback(&client, resolved.as_deref()).await?;
                print_json(response)?;
            }
            WdaSub::SendKeys { session_id, text } => {
                let response = send_keys_with_fallback(&client, &session_id, &text).await?;
                print_json(response)?;
            }
            WdaSub::Swipe {
                session_id,
                start_x,
                start_y,
                end_x,
                end_y,
                duration,
            } => {
                let response = client
                    .post(
                        &format!("/session/{session_id}/wda/dragfromtoforduration"),
                        serde_json::json!({
                            "fromX": start_x,
                            "fromY": start_y,
                            "toX": end_x,
                            "toY": end_y,
                            "duration": duration,
                        }),
                    )
                    .await?;
                print_json(response)?;
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
struct WdaHttpError {
    status: u16,
    message: String,
}

impl std::fmt::Display for WdaHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for WdaHttpError {}

fn is_wda_not_found(error: &anyhow::Error) -> bool {
    error.chain().any(|source| {
        source
            .downcast_ref::<WdaHttpError>()
            .is_some_and(|err| err.status == 404)
    })
}

trait WdaRequester {
    fn get_json<'a>(
        &'a self,
        path: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + 'a>>;

    fn post_json<'a>(
        &'a self,
        path: &'a str,
        payload: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + 'a>>;
}

impl WdaRequester for WdaHttpClient {
    fn get_json<'a>(
        &'a self,
        path: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(self.get(path))
    }

    fn post_json<'a>(
        &'a self,
        path: &'a str,
        payload: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(self.post(path, payload))
    }
}

struct WdaHttpClient {
    transport: WdaTransport,
    timeout: std::time::Duration,
    cached_session_id: tokio::sync::Mutex<Option<String>>,
}

enum WdaTransport {
    Http {
        client: reqwest::Client,
        base_url: String,
    },
    DevicePort {
        udid: String,
        port: u16,
    },
}

impl WdaHttpClient {
    fn new_http(base_url: String, timeout_secs: u64) -> Result<Self> {
        let timeout = std::time::Duration::from_secs(timeout_secs);
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .context("failed to create WDA HTTP client")?;
        Ok(Self {
            transport: WdaTransport::Http {
                client,
                base_url: base_url.trim_end_matches('/').to_string(),
            },
            timeout,
            cached_session_id: tokio::sync::Mutex::new(None),
        })
    }

    fn new_device_port(udid: String, port: u16, timeout_secs: u64) -> Self {
        Self {
            transport: WdaTransport::DevicePort { udid, port },
            timeout: std::time::Duration::from_secs(timeout_secs),
            cached_session_id: tokio::sync::Mutex::new(None),
        }
    }

    async fn get(&self, path: &str) -> Result<Value> {
        let value = match &self.transport {
            WdaTransport::Http { client, base_url } => {
                self.request_http(client.get(Self::url(base_url, path)))
                    .await?
            }
            WdaTransport::DevicePort { udid, port } => {
                self.request_device_port(udid, *port, "GET", path, None)
                    .await?
            }
        };
        if path == "/status" {
            if let Some(session_id) = extract_session_id(&value) {
                *self.cached_session_id.lock().await = Some(session_id);
            }
        }
        Ok(value)
    }

    async fn post(&self, path: &str, payload: Value) -> Result<Value> {
        let value = match &self.transport {
            WdaTransport::Http { client, base_url } => {
                self.request_http(
                    client
                        .post(Self::url(base_url, path))
                        .header(reqwest::header::CONTENT_TYPE, "application/json")
                        .body(payload.to_string()),
                )
                .await?
            }
            WdaTransport::DevicePort { udid, port } => {
                self.request_device_port(udid, *port, "POST", path, Some(&payload))
                    .await?
            }
        };
        if path == "/session" {
            if let Some(session_id) = extract_session_id(&value) {
                *self.cached_session_id.lock().await = Some(session_id);
            }
        }
        Ok(value)
    }

    async fn request_http(&self, request: reqwest::RequestBuilder) -> Result<Value> {
        let response = request.send().await?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .with_context(|| format!("WDA returned non-JSON response with HTTP {status}"))?;
        let value = if bytes.is_empty() {
            Value::Object(Default::default())
        } else {
            serde_json::from_slice::<Value>(&bytes)
                .with_context(|| format!("WDA returned non-JSON response with HTTP {status}"))?
        };
        if status.is_client_error() || status.is_server_error() || wda_status_is_error(&value) {
            return Err(WdaHttpError {
                status: status.as_u16(),
                message: format!(
                    "WDA request failed with HTTP {status}: {}",
                    format_wda_error(&value)
                ),
            }
            .into());
        }
        Ok(value)
    }

    async fn request_device_port(
        &self,
        udid: &str,
        port: u16,
        method: &str,
        path: &str,
        payload: Option<&Value>,
    ) -> Result<Value> {
        let request = build_device_http_request(method, path, payload);
        let fut = async {
            let mut mux = MuxClient::connect().await?;
            let device = mux
                .list_devices()
                .await?
                .into_iter()
                .find(|device| device.serial_number == udid)
                .ok_or_else(|| anyhow::anyhow!("device not found: {udid}"))?;
            let mut stream = MuxClient::connect()
                .await?
                .connect_to_port(device.device_id, port)
                .await?;
            stream.write_all(request.as_bytes()).await?;
            stream.flush().await?;

            read_device_http_json_response(&mut stream).await
        };

        tokio::time::timeout(self.timeout, fut)
            .await
            .map_err(|error| {
                anyhow::Error::new(error)
                    .context(format!("timed out waiting for WDA device port {port}"))
            })?
    }

    fn url(base_url: &str, path: &str) -> String {
        format!("{}{}", base_url, path)
    }
}

fn print_json(value: Value) -> Result<()> {
    crate::output::outln!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

fn session_payload(bundle_id: Option<&str>) -> Value {
    let mut caps = serde_json::Map::new();
    if let Some(bundle_id) = bundle_id {
        caps.insert("bundleId".to_string(), Value::String(bundle_id.to_string()));
    }
    serde_json::json!({
        "capabilities": { "alwaysMatch": caps },
        "desiredCapabilities": caps,
    })
}

fn session_path(session_id: Option<&str>, suffix: &str) -> String {
    match session_id {
        Some(session_id) => format!("/session/{session_id}/{suffix}"),
        None => format!("/{suffix}"),
    }
}

fn element_id(response: &Value) -> Option<&str> {
    let value = response.get("value")?.as_object()?;
    value
        .get("ELEMENT")
        .or_else(|| value.get("element-6066-11e4-a52e-4f735466cecf"))
        .or_else(|| value.get("element"))
        .and_then(Value::as_str)
}

fn wda_status_is_error(value: &Value) -> bool {
    match value.get("status") {
        None => false,
        Some(Value::Number(n)) => n.as_i64() != Some(0),
        Some(Value::String(s)) => s != "0",
        Some(_) => true,
    }
}

fn format_wda_error(value: &Value) -> String {
    value
        .get("value")
        .and_then(|value| {
            value
                .get("message")
                .or_else(|| value.get("error"))
                .and_then(Value::as_str)
                .or_else(|| value.as_str())
        })
        .unwrap_or("unknown WDA error")
        .to_string()
}

fn build_device_http_request(method: &str, path: &str, payload: Option<&Value>) -> String {
    let body = payload.map(Value::to_string).unwrap_or_default();
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nAccept: application/json\r\n"
    );
    if payload.is_some() {
        request.push_str("Content-Type: application/json\r\n");
    }
    request.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    request
}

fn extract_session_id(response: &Value) -> Option<String> {
    response
        .get("sessionId")
        .or_else(|| response.pointer("/value/sessionId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(ToOwned::to_owned)
}

async fn resolve_active_session_id(client: &WdaHttpClient) -> Option<String> {
    if let Some(cached) = client.cached_session_id.lock().await.clone() {
        return Some(cached);
    }
    let session_id = resolve_session_id_from_status(client).await;
    if let Some(id) = session_id.clone() {
        *client.cached_session_id.lock().await = Some(id);
    }
    session_id
}

async fn resolve_session_id_from_status<R: WdaRequester>(requester: &R) -> Option<String> {
    requester
        .get_json("/status")
        .await
        .ok()
        .and_then(|status| extract_session_id(&status))
}

async fn press_button_with_fallback<R: WdaRequester>(
    requester: &R,
    name: &str,
    session_id: Option<&str>,
) -> Result<Value> {
    let normalized = normalize_button_name(name);
    if let Some(session_id) = session_id {
        match requester
            .post_json(
                &format!("/session/{session_id}/wda/pressButton"),
                serde_json::json!({ "name": normalized }),
            )
            .await
        {
            Ok(response) => return Ok(response),
            Err(error) if is_wda_not_found(&error) => {}
            Err(error) => return Err(error),
        }
        let key = normalize_key_name(normalized);
        match requester
            .post_json(
                &format!("/session/{session_id}/wda/keys"),
                serde_json::json!({ "keys": [key] }),
            )
            .await
        {
            Ok(response) => return Ok(response),
            Err(error) if is_wda_not_found(&error) => {}
            Err(error) => return Err(error),
        }
    }
    if normalized == "home" {
        return requester
            .post_json("/wda/homescreen", serde_json::json!({}))
            .await;
    }
    Err(WdaHttpError {
        status: 404,
        message: "This WDA build cannot press buttons: it has neither the pressButton nor the keys endpoint.".to_string(),
    }
    .into())
}

async fn unlock_with_fallback<R: WdaRequester>(
    requester: &R,
    session_id: Option<&str>,
) -> Result<Value> {
    if let Some(session_id) = session_id {
        match requester
            .post_json(
                &format!("/session/{session_id}/wda/unlock"),
                serde_json::json!({}),
            )
            .await
        {
            Ok(response) => return Ok(response),
            Err(error) if is_wda_not_found(&error) => {}
            Err(error) => return Err(error),
        }
    }
    match requester
        .post_json("/wda/unlock", serde_json::json!({}))
        .await
    {
        Ok(response) => Ok(response),
        Err(error) if is_wda_not_found(&error) => Err(WdaHttpError {
            status: 404,
            message: "This WDA build cannot unlock the device: it has no unlock endpoint."
                .to_string(),
        }
        .into()),
        Err(error) => Err(error),
    }
}

async fn send_keys_with_fallback<R: WdaRequester>(
    requester: &R,
    session_id: &str,
    text: &str,
) -> Result<Value> {
    let payload = serde_json::json!({
        "value": text.chars().map(|ch| ch.to_string()).collect::<Vec<_>>()
    });
    match requester
        .post_json(&format!("/session/{session_id}/wda/keys"), payload.clone())
        .await
    {
        Ok(response) => Ok(response),
        Err(error) if is_wda_not_found(&error) => {
            requester
                .post_json(&format!("/session/{session_id}/keys"), payload)
                .await
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
fn parse_device_http_json_response(response: &[u8]) -> Result<Value> {
    let header_end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .context("WDA device port returned an invalid HTTP response")?;
    let headers = std::str::from_utf8(&response[..header_end])
        .context("WDA device port returned non-UTF8 HTTP headers")?;
    let status = parse_http_status(headers)?;
    let raw_body = &response[header_end + 4..];
    let body_owned;
    let body = if is_chunked_encoding(headers) {
        body_owned = decode_chunked_body(raw_body, MAX_WDA_BODY_BYTES)?;
        body_owned.as_slice()
    } else if let Some(len) = content_length(headers) {
        &raw_body[..len.min(raw_body.len())]
    } else {
        raw_body
    };
    parse_wda_json_body(status, body)
}

fn parse_http_status(headers: &str) -> Result<u16> {
    headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .context("WDA device port returned an invalid HTTP status line")
}

fn parse_wda_json_body(status: u16, body: &[u8]) -> Result<Value> {
    let value = if body.is_empty() {
        Value::Object(Default::default())
    } else {
        serde_json::from_slice::<Value>(body)
            .with_context(|| format!("WDA returned non-JSON response with HTTP {status}"))?
    };
    if status >= 400 || wda_status_is_error(&value) {
        return Err(WdaHttpError {
            status,
            message: format!(
                "WDA request failed with HTTP {status}: {}",
                format_wda_error(&value)
            ),
        }
        .into());
    }
    Ok(value)
}

async fn read_device_http_json_response<R>(reader: &mut R) -> Result<Value>
where
    R: AsyncRead + Unpin,
{
    let mut response = Vec::with_capacity(8192);
    let header_end = loop {
        if response.len() >= MAX_WDA_HEADER_BYTES {
            anyhow::bail!("WDA device port response headers exceeded {MAX_WDA_HEADER_BYTES} bytes");
        }
        let mut byte = [0u8; 1];
        reader
            .read_exact(&mut byte)
            .await
            .context("read WDA device port response headers")?;
        response.push(byte[0]);
        if let Some(pos) = response.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos;
        }
    };

    let headers = std::str::from_utf8(&response[..header_end])
        .context("WDA device port returned non-UTF8 HTTP headers")?;
    let status = parse_http_status(headers)?;

    let body = if is_chunked_encoding(headers) {
        read_chunked_body(reader, MAX_WDA_BODY_BYTES).await?
    } else if let Some(body_len) = content_length(headers) {
        if body_len > MAX_WDA_BODY_BYTES {
            anyhow::bail!("WDA device port response body exceeded {MAX_WDA_BODY_BYTES} bytes");
        }
        let mut body = vec![0u8; body_len];
        reader
            .read_exact(&mut body)
            .await
            .context("read WDA device port response body")?;
        body
    } else {
        let mut body = Vec::new();
        reader
            .take((MAX_WDA_BODY_BYTES + 1) as u64)
            .read_to_end(&mut body)
            .await
            .context("read WDA device port response body until EOF")?;
        if body.len() > MAX_WDA_BODY_BYTES {
            anyhow::bail!("WDA device port response body exceeded {MAX_WDA_BODY_BYTES} bytes");
        }
        body
    };

    parse_wda_json_body(status, &body)
}

fn is_chunked_encoding(headers: &str) -> bool {
    headers.lines().any(|line| {
        let Some((name, value)) = line.split_once(':') else {
            return false;
        };
        name.eq_ignore_ascii_case("transfer-encoding")
            && value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
    })
}

fn parse_chunk_size(line: &[u8]) -> Result<usize> {
    let text =
        std::str::from_utf8(line).context("WDA device port chunk size line was not valid UTF-8")?;
    let size_token = text.split(';').next().unwrap_or("").trim();
    usize::from_str_radix(size_token, 16)
        .context("WDA device port returned an invalid HTTP chunk size")
}

#[cfg(test)]
fn decode_chunked_body(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    let mut pos = 0usize;
    let mut out = Vec::new();
    loop {
        let line_end = raw[pos..]
            .windows(2)
            .position(|window| window == b"\r\n")
            .context("WDA device port chunked body missing CRLF terminator")?;
        let size = parse_chunk_size(&raw[pos..pos + line_end])?;
        pos += line_end + 2;
        if size == 0 {
            break;
        }
        if out.len().saturating_add(size) > max_bytes {
            anyhow::bail!("WDA device port response body exceeded {max_bytes} bytes");
        }
        let end = pos
            .checked_add(size)
            .filter(|end| *end <= raw.len())
            .context("WDA device port chunked body was truncated")?;
        out.extend_from_slice(&raw[pos..end]);
        pos = end;
        if raw.get(pos..pos + 2) != Some(b"\r\n") {
            anyhow::bail!("WDA device port chunk missing trailing CRLF");
        }
        pos += 2;
    }
    Ok(out)
}

async fn read_crlf_line<R>(reader: &mut R, max_len: usize) -> Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let mut line = Vec::new();
    loop {
        if line.len() >= max_len {
            anyhow::bail!("WDA device port HTTP chunk header exceeded {max_len} bytes");
        }
        let mut byte = [0u8; 1];
        reader
            .read_exact(&mut byte)
            .await
            .context("read WDA device port chunk line")?;
        line.push(byte[0]);
        if line.ends_with(b"\r\n") {
            line.truncate(line.len() - 2);
            return Ok(line);
        }
    }
}

async fn read_chunked_body<R>(reader: &mut R, max_bytes: usize) -> Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let mut out = Vec::new();
    loop {
        let size_line = read_crlf_line(reader, 1024).await?;
        let size = parse_chunk_size(&size_line)?;
        if size == 0 {
            let mut trailer_bytes = 0usize;
            loop {
                let trailer = read_crlf_line(reader, 4096).await?;
                if trailer.is_empty() {
                    return Ok(out);
                }
                trailer_bytes += trailer.len() + 2;
                if trailer_bytes > MAX_WDA_HEADER_BYTES {
                    anyhow::bail!(
                        "WDA device port chunk trailers exceeded {MAX_WDA_HEADER_BYTES} bytes"
                    );
                }
            }
        }
        if out.len().saturating_add(size) > max_bytes {
            anyhow::bail!("WDA device port response body exceeded {max_bytes} bytes");
        }
        let start = out.len();
        out.resize(start + size, 0);
        reader
            .read_exact(&mut out[start..])
            .await
            .context("read WDA device port chunk data")?;
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .await
            .context("read WDA device port chunk terminator")?;
        if &crlf != b"\r\n" {
            anyhow::bail!("WDA device port chunk missing trailing CRLF");
        }
    }
}

fn content_length(headers: &str) -> Option<usize> {
    headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse::<usize>().ok())
            .flatten()
    })
}

fn normalize_button_name(name: &str) -> &str {
    match name
        .trim()
        .to_ascii_lowercase()
        .replace(['-', '_'], "")
        .as_str()
    {
        "home" => "home",
        "volumeup" | "volup" | "volumeupbutton" => "volumeUp",
        "volumedown" | "voldown" | "volumedownbutton" => "volumeDown",
        "lock" | "lockscreen" | "sleep" | "power" => "lock",
        _ => name,
    }
}

fn normalize_key_name(name: &str) -> &str {
    match name
        .trim()
        .to_ascii_lowercase()
        .replace(['-', '_'], "")
        .as_str()
    {
        "home" => "HOME",
        "volumeup" | "volup" | "volumeupbutton" => "VOLUME_UP",
        "volumedown" | "voldown" | "volumedownbutton" => "VOLUME_DOWN",
        "lock" | "lockscreen" | "sleep" | "power" => "LOCK",
        _ => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_both_legacy_and_w3c_element_ids() {
        assert_eq!(
            element_id(&serde_json::json!({ "value": { "ELEMENT": "legacy" }})),
            Some("legacy")
        );
        assert_eq!(
            element_id(&serde_json::json!({
                "value": { "element-6066-11e4-a52e-4f735466cecf": "w3c" }
            })),
            Some("w3c")
        );
    }

    #[test]
    fn session_payload_sets_bundle_id_in_both_capability_shapes() {
        let payload = session_payload(Some("com.example.Aut"));
        assert_eq!(
            payload["capabilities"]["alwaysMatch"]["bundleId"],
            "com.example.Aut"
        );
        assert_eq!(
            payload["desiredCapabilities"]["bundleId"],
            "com.example.Aut"
        );
    }

    #[test]
    fn builds_device_http_request_with_json_body() {
        let payload = serde_json::json!({ "name": "home" });
        let request = build_device_http_request("POST", "/wda/pressButton", Some(&payload));

        assert!(request.starts_with("POST /wda/pressButton HTTP/1.1\r\n"));
        assert!(request.contains("Host: 127.0.0.1\r\n"));
        assert!(request.contains("Content-Type: application/json\r\n"));
        assert!(request.contains("Content-Length: 15\r\n"));
        assert!(request.ends_with("\r\n\r\n{\"name\":\"home\"}"));
    }

    #[test]
    fn parses_device_http_json_response_body() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Length: 24\r\n\r\n{\"value\":{\"ready\":true}}";
        let value = parse_device_http_json_response(response).unwrap();

        assert_eq!(value["value"]["ready"], true);
    }

    #[tokio::test]
    async fn reads_device_http_response_from_content_length_without_eof() {
        let response =
            b"HTTP/1.1 200 OK\r\nContent-Length: 24\r\n\r\n{\"value\":{\"ready\":true}}ignored";
        let mut reader = std::io::Cursor::new(response);

        let value = read_device_http_json_response(&mut reader).await.unwrap();

        assert_eq!(value["value"]["ready"], true);
        let expected_position = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap()
            + 4
            + 24;
        assert_eq!(reader.position(), expected_position as u64);
    }

    #[tokio::test]
    async fn reads_device_http_chunked_response_and_eof_response() {
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
            10;ext=1\r\n{\"value\":{\"ready\r\n\
            8\r\n\":true}}\r\n\
            0\r\nX-Trailer: ok\r\n\r\n";
        let mut reader = std::io::Cursor::new(&chunked[..]);
        let value = read_device_http_json_response(&mut reader).await.unwrap();
        assert_eq!(value["value"]["ready"], true);

        let eof = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"value\":{\"eof\":true}}";
        let mut reader = std::io::Cursor::new(&eof[..]);
        let value = read_device_http_json_response(&mut reader).await.unwrap();
        assert_eq!(value["value"]["eof"], true);

        let not_found =
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 27\r\n\r\n{\"value\":{\"error\":\"no\"}}\n  ";
        let err = parse_device_http_json_response(not_found).unwrap_err();
        assert!(is_wda_not_found(&err));
    }

    #[tokio::test]
    async fn wda_404_fallback_chains_and_status_session_resolution() {
        struct MockRequester {
            calls: std::sync::Mutex<Vec<(String, String, Option<Value>)>>,
            responses: std::collections::HashMap<String, Result<Value, u16>>,
        }
        impl MockRequester {
            fn handle(&self, method: &str, path: &str, payload: Option<Value>) -> Result<Value> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((method.into(), path.into(), payload));
                match self.responses.get(path) {
                    Some(Ok(value)) => Ok(value.clone()),
                    Some(Err(status)) => Err(WdaHttpError {
                        status: *status,
                        message: format!("HTTP {status}"),
                    }
                    .into()),
                    None => Err(WdaHttpError {
                        status: 404,
                        message: "HTTP 404".into(),
                    }
                    .into()),
                }
            }
        }
        impl WdaRequester for MockRequester {
            fn get_json<'a>(
                &'a self,
                path: &'a str,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + 'a>>
            {
                let res = self.handle("GET", path, None);
                Box::pin(async move { res })
            }
            fn post_json<'a>(
                &'a self,
                path: &'a str,
                payload: Value,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + 'a>>
            {
                let res = self.handle("POST", path, Some(payload));
                Box::pin(async move { res })
            }
        }

        // press-button home falls back pressButton -> keys(HOME) -> /wda/homescreen
        {
            let mock = MockRequester {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: std::collections::HashMap::from_iter([(
                    "/wda/homescreen".into(),
                    Ok(serde_json::json!({"value": null})),
                )]),
            };
            press_button_with_fallback(&mock, "home", Some("S1"))
                .await
                .unwrap();
            let calls = mock.calls.lock().unwrap();
            assert_eq!(calls[0].1, "/session/S1/wda/pressButton");
            assert_eq!(calls[1].1, "/session/S1/wda/keys");
            assert_eq!(calls[1].2, Some(serde_json::json!({"keys": ["HOME"]})));
            assert_eq!(calls[2].1, "/wda/homescreen");
        }

        // press-button volumeUp falls back to keys(VOLUME_UP)
        {
            let mock = MockRequester {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: std::collections::HashMap::from_iter([(
                    "/session/S1/wda/keys".into(),
                    Ok(serde_json::json!({"value": null})),
                )]),
            };
            press_button_with_fallback(&mock, "volume_up", Some("S1"))
                .await
                .unwrap();
            let calls = mock.calls.lock().unwrap();
            assert_eq!(calls[0].1, "/session/S1/wda/pressButton");
            assert_eq!(calls[1].2, Some(serde_json::json!({"keys": ["VOLUME_UP"]})));
        }

        // unlock falls back /session/S1/wda/unlock -> /wda/unlock
        {
            let mock = MockRequester {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: std::collections::HashMap::from_iter([(
                    "/wda/unlock".into(),
                    Ok(serde_json::json!({"value": null})),
                )]),
            };
            unlock_with_fallback(&mock, Some("S1")).await.unwrap();
            let calls = mock.calls.lock().unwrap();
            assert_eq!(calls[0].1, "/session/S1/wda/unlock");
            assert_eq!(calls[1].1, "/wda/unlock");
        }

        // send-keys falls back /session/S1/wda/keys -> /session/S1/keys
        {
            let mock = MockRequester {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: std::collections::HashMap::from_iter([(
                    "/session/S1/keys".into(),
                    Ok(serde_json::json!({"value": null})),
                )]),
            };
            send_keys_with_fallback(&mock, "S1", "hi").await.unwrap();
            let calls = mock.calls.lock().unwrap();
            assert_eq!(calls[0].1, "/session/S1/wda/keys");
            assert_eq!(calls[1].1, "/session/S1/keys");
            assert_eq!(calls[1].2, Some(serde_json::json!({"value": ["h", "i"]})));
        }

        // non-404 errors stop fallback immediately
        {
            let mock = MockRequester {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: std::collections::HashMap::from_iter([(
                    "/session/S1/wda/keys".into(),
                    Err(500),
                )]),
            };
            assert!(!is_wda_not_found(
                &send_keys_with_fallback(&mock, "S1", "hi")
                    .await
                    .unwrap_err()
            ));
            assert_eq!(mock.calls.lock().unwrap().len(), 1);
        }

        // /status sessionId extraction covers both top-level and value.sessionId
        let mock = MockRequester {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: std::collections::HashMap::from_iter([(
                "/status".into(),
                Ok(serde_json::json!({"value": {"sessionId": "ACTIVE-1"}})),
            )]),
        };
        assert_eq!(
            resolve_session_id_from_status(&mock).await.as_deref(),
            Some("ACTIVE-1")
        );
        assert_eq!(
            extract_session_id(&serde_json::json!({"sessionId": "TOP-1"})).as_deref(),
            Some("TOP-1")
        );
    }
}
