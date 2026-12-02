//! Diagnostics relay service.
//!
//! Provides access to device diagnostic info and MobileGestalt queries.
//! Service: `com.apple.mobile.diagnostics_relay`
//!
//! Protocol: lockdown plist framing (4-byte BE length prefix).

use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use crate::plist_json::{self, DataEncoding, PlistJsonPolicy};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    time::Instant,
};

pub const SERVICE_NAME: &str = "com.apple.mobile.diagnostics_relay";

service_error!(
    DiagnosticsError,
    between {
    #[error("mobilegestalt deprecated: {0}")]
    Deprecated(String),
    },
    after {},
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct BatteryDiagnostics {
    #[serde(default)]
    pub instant_amperage: Option<i64>,
    #[serde(default)]
    pub amperage: Option<i64>,
    #[serde(default)]
    pub temperature: Option<i64>,
    #[serde(default)]
    pub voltage: Option<i64>,
    #[serde(default)]
    pub is_charging: Option<bool>,
    #[serde(default)]
    pub current_capacity: Option<i64>,
    #[serde(default)]
    pub design_capacity: Option<u64>,
    #[serde(default)]
    pub nominal_charge_capacity: Option<u64>,
    #[serde(default)]
    pub absolute_capacity: Option<u64>,
    #[serde(default)]
    pub apple_raw_current_capacity: Option<u64>,
    #[serde(default)]
    pub apple_raw_max_capacity: Option<u64>,
    #[serde(default)]
    pub cycle_count: Option<u64>,
    #[serde(default)]
    pub at_critical_level: Option<bool>,
    #[serde(default)]
    pub at_warn_level: Option<bool>,
}

impl BatteryDiagnostics {
    /// Effective battery current in mA, preferring `InstantAmperage` and falling
    /// back to `Amperage` when `InstantAmperage` is unavailable.
    pub fn effective_amperage(&self) -> Option<i64> {
        self.instant_amperage.or(self.amperage)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct MobileGestaltRequest<'a> {
    request: &'static str,
    #[serde(rename = "MobileGestaltKeys")]
    keys: Vec<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct IoRegistryRequest<'a> {
    request: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    entry_class: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    entry_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_plane: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoRegistryQuery<'a> {
    pub entry_class: Option<&'a str>,
    pub entry_name: Option<&'a str>,
    pub current_plane: Option<&'a str>,
}

impl<'a> IoRegistryQuery<'a> {
    pub fn by_class(entry_class: &'a str) -> Self {
        Self {
            entry_class: Some(entry_class),
            entry_name: None,
            current_plane: None,
        }
    }
}

/// Diagnostics relay client with explicit operation deadline and connection state.
#[derive(Debug)]
pub struct DiagnosticsClient<S> {
    pub(crate) stream: Option<S>,
    usable: bool,
    operation_timeout: Option<Duration>,
}

impl<S> DiagnosticsClient<S> {
    pub fn new(stream: S) -> Self {
        Self {
            stream: Some(stream),
            usable: true,
            operation_timeout: None,
        }
    }

    pub fn is_usable(&self) -> bool {
        self.usable && self.stream.is_some()
    }

    pub fn set_operation_timeout(&mut self, timeout: Option<Duration>) {
        self.operation_timeout = timeout;
    }

    pub fn with_operation_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.set_operation_timeout(timeout);
        self
    }

    fn ensure_usable(&self) -> Result<(), DiagnosticsError> {
        if self.is_usable() {
            Ok(())
        } else {
            Err(DiagnosticsError::Protocol(
                "diagnostics connection is unusable; reconnect before another request".into(),
            ))
        }
    }

    fn deadline(&self) -> Result<Option<Instant>, DiagnosticsError> {
        self.ensure_usable()?;
        match self.operation_timeout {
            Some(budget) if budget.is_zero() => Err(elapsed_budget()),
            Some(budget) => Instant::now().checked_add(budget).map(Some).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "diagnostics operation deadline is too large",
                )
                .into()
            }),
            None => Ok(None),
        }
    }

    fn begin_request(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<DiagnosticsRequest<'_, S>, DiagnosticsError> {
        self.ensure_usable()?;
        let stream = self.stream.take();
        Ok(DiagnosticsRequest {
            client: self,
            stream,
            deadline,
            progressed: false,
            failed: false,
        })
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> DiagnosticsClient<S> {
    pub async fn query_mobile_gestalt(
        &mut self,
        keys: &[&str],
    ) -> Result<plist::Value, DiagnosticsError> {
        let deadline = self.deadline()?;
        check_deadline(deadline, Ok(()))?;
        let mut request = self.begin_request(deadline)?;
        let result = await_operation(deadline, async {
            let mut io = request.io();
            send_plist(
                &mut io,
                &MobileGestaltRequest {
                    request: "MobileGestalt",
                    keys: keys.to_vec(),
                },
            )
            .await?;
            let response = recv_response_dict(&mut io).await?;
            let diagnostics = extract_diagnostics_payload(&response)?;
            extract_mobile_gestalt_payload(diagnostics)
        })
        .await;
        request.finish(check_deadline(deadline, result), false)
    }

    pub async fn query_all_values(&mut self) -> Result<plist::Value, DiagnosticsError> {
        let deadline = self.deadline()?;
        check_deadline(deadline, Ok(()))?;
        let mut request = self.begin_request(deadline)?;
        let result = await_operation(deadline, async {
            let mut io = request.io();
            #[derive(Serialize)]
            #[serde(rename_all = "PascalCase")]
            struct AllRequest {
                request: &'static str,
            }
            send_plist(&mut io, &AllRequest { request: "All" }).await?;
            let response = recv_response_dict(&mut io).await?;
            extract_diagnostics_payload(&response)
        })
        .await;
        request.finish(check_deadline(deadline, result), false)
    }

    pub async fn query_battery(&mut self) -> Result<BatteryDiagnostics, DiagnosticsError> {
        let deadline = self.deadline()?;
        check_deadline(deadline, Ok(()))?;
        let mut request = self.begin_request(deadline)?;
        let result = await_operation(deadline, async {
            let mut io = request.io();
            query_battery(&mut io).await
        })
        .await;
        request.finish(check_deadline(deadline, result), false)
    }

    pub async fn query_ioregistry(
        &mut self,
        entry_class: &str,
    ) -> Result<plist::Value, DiagnosticsError> {
        self.query_ioregistry_with(IoRegistryQuery::by_class(entry_class))
            .await
    }

    pub async fn query_ioregistry_with(
        &mut self,
        query: IoRegistryQuery<'_>,
    ) -> Result<plist::Value, DiagnosticsError> {
        if query.entry_class.is_none() && query.entry_name.is_none() {
            return Err(DiagnosticsError::Protocol(
                "IORegistry query requires EntryClass or EntryName".into(),
            ));
        }
        let deadline = self.deadline()?;
        check_deadline(deadline, Ok(()))?;
        let mut request = self.begin_request(deadline)?;
        let result = await_operation(deadline, async {
            let mut io = request.io();
            send_plist(
                &mut io,
                &IoRegistryRequest {
                    request: "IORegistry",
                    entry_class: query.entry_class,
                    entry_name: query.entry_name,
                    current_plane: query.current_plane,
                },
            )
            .await?;
            let response = recv_response_dict(&mut io).await?;
            let diagnostics = extract_diagnostics_payload(&response)?;
            let dict = diagnostics.into_dictionary().ok_or_else(|| {
                DiagnosticsError::Protocol("diagnostics payload was not a dictionary".into())
            })?;
            let io_registry = dict.get("IORegistry").cloned().ok_or_else(|| {
                DiagnosticsError::Protocol("diagnostics missing IORegistry".into())
            })?;
            Ok(io_registry)
        })
        .await;
        request.finish(check_deadline(deadline, result), false)
    }

    pub async fn reboot(&mut self) -> Result<(), DiagnosticsError> {
        let deadline = self.deadline()?;
        check_deadline(deadline, Ok(()))?;
        let mut request = self.begin_request(deadline)?;
        let result = await_operation(deadline, async {
            let mut io = request.io();
            #[derive(Serialize)]
            #[serde(rename_all = "PascalCase")]
            struct Request {
                request: &'static str,
            }
            send_plist(&mut io, &Request { request: "Restart" }).await?;
            match recv_plist_raw(&mut io).await {
                Ok(_) => Ok(()),
                Err(DiagnosticsError::Io(err))
                    if err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    Ok(())
                }
                Err(err) => Err(err),
            }
        })
        .await;
        request.finish(check_deadline(deadline, result), true)
    }

    pub async fn shutdown(&mut self) -> Result<(), DiagnosticsError> {
        let deadline = self.deadline()?;
        check_deadline(deadline, Ok(()))?;
        let mut request = self.begin_request(deadline)?;
        let result = await_operation(deadline, async {
            let mut io = request.io();
            #[derive(Serialize)]
            #[serde(rename_all = "PascalCase")]
            struct Request {
                request: &'static str,
                wait_for_disconnect: bool,
                display_fail: bool,
                display_pass: bool,
            }
            send_plist(
                &mut io,
                &Request {
                    request: "Shutdown",
                    wait_for_disconnect: true,
                    display_fail: true,
                    display_pass: true,
                },
            )
            .await?;
            let response = recv_plist_raw(&mut io).await?;
            let response: plist::Value = plist::from_bytes(&response)?;
            let status = response
                .as_dictionary()
                .and_then(|dict| dict.get("Status"))
                .and_then(plist::Value::as_string);
            if status == Some("Success") {
                Ok(())
            } else {
                Err(DiagnosticsError::Protocol(format!(
                    "could not shutdown, response: {}",
                    render_plist_value(&response)
                )))
            }
        })
        .await;
        request.finish(check_deadline(deadline, result), true)
    }
}

struct DiagnosticsRequest<'a, S> {
    client: &'a mut DiagnosticsClient<S>,
    stream: Option<S>,
    deadline: Option<Instant>,
    progressed: bool,
    failed: bool,
}

impl<S> DiagnosticsRequest<'_, S> {
    fn io(&mut self) -> DiagnosticsIo<'_, S> {
        DiagnosticsIo {
            inner: self.stream.as_mut().expect("active diagnostics stream"),
            deadline: self.deadline,
            progressed: &mut self.progressed,
            failed: &mut self.failed,
        }
    }

    fn finish<T>(
        mut self,
        result: Result<T, DiagnosticsError>,
        terminal: bool,
    ) -> Result<T, DiagnosticsError> {
        if !self.failed && !terminal && (result.is_ok() || !self.progressed) {
            self.client.stream = self.stream.take();
        } else {
            self.client.usable = false;
        }
        result
    }
}

impl<S> Drop for DiagnosticsRequest<'_, S> {
    fn drop(&mut self) {
        if self.stream.is_none() {
            return;
        }
        if self.progressed || self.failed {
            self.client.usable = false;
        } else {
            self.client.stream = self.stream.take();
        }
    }
}

struct DiagnosticsIo<'a, S> {
    inner: &'a mut S,
    deadline: Option<Instant>,
    progressed: &'a mut bool,
    failed: &'a mut bool,
}

impl<S> DiagnosticsIo<'_, S> {
    fn expired(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for DiagnosticsIo<'_, S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.expired() {
            return Poll::Pending;
        }
        let before = buf.filled().len();
        let requested = buf.remaining() > 0;
        let result = Pin::new(&mut *self.inner).poll_read(cx, buf);
        *self.progressed |= buf.filled().len() > before;
        *self.failed |= matches!(result, Poll::Ready(Err(_)))
            || (requested && matches!(result, Poll::Ready(Ok(()))) && buf.filled().len() == before);
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for DiagnosticsIo<'_, S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.expired() {
            return Poll::Pending;
        }
        let result = Pin::new(&mut *self.inner).poll_write(cx, bytes);
        *self.progressed |= matches!(result, Poll::Ready(Ok(n)) if n > 0);
        *self.failed |= matches!(result, Poll::Ready(Err(_)))
            || (!bytes.is_empty() && matches!(result, Poll::Ready(Ok(0))));
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if self.expired() {
            return Poll::Pending;
        }
        let result = Pin::new(&mut *self.inner).poll_flush(cx);
        *self.failed |= matches!(result, Poll::Ready(Err(_)));
        result
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if self.expired() {
            return Poll::Pending;
        }
        let result = Pin::new(&mut *self.inner).poll_shutdown(cx);
        *self.failed |= matches!(result, Poll::Ready(Err(_)));
        result
    }
}

fn elapsed_budget() -> DiagnosticsError {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "diagnostics operation budget elapsed",
    )
    .into()
}

fn check_deadline<T>(
    deadline: Option<Instant>,
    result: Result<T, DiagnosticsError>,
) -> Result<T, DiagnosticsError> {
    if result.is_ok() && deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        Err(elapsed_budget())
    } else {
        result
    }
}

async fn await_operation<T>(
    deadline: Option<Instant>,
    operation: impl Future<Output = Result<T, DiagnosticsError>>,
) -> Result<T, DiagnosticsError> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, operation)
            .await
            .map_err(|error| {
                DiagnosticsError::Io(crate::error::context::retained_io(
                    std::io::ErrorKind::TimedOut,
                    "diagnostics operation deadline",
                    error,
                ))
            })?,
        None => operation.await,
    }
}

/// Query MobileGestalt keys from the device.
pub async fn query_mobile_gestalt<S>(
    stream: &mut S,
    keys: &[&str],
) -> Result<plist::Value, DiagnosticsError>
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    send_plist(
        stream,
        &MobileGestaltRequest {
            request: "MobileGestalt",
            keys: keys.to_vec(),
        },
    )
    .await?;

    let response = recv_response_dict(stream).await?;
    let diagnostics = extract_diagnostics_payload(&response)?;

    extract_mobile_gestalt_payload(diagnostics)
}

/// Query the complete diagnostics payload exposed by diagnostics_relay.
pub async fn query_all_values<S>(stream: &mut S) -> Result<plist::Value, DiagnosticsError>
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct AllRequest {
        request: &'static str,
    }

    send_plist(stream, &AllRequest { request: "All" }).await?;
    let response = recv_response_dict(stream).await?;
    extract_diagnostics_payload(&response)
}

/// Query the battery IORegistry block exposed by diagnostics_relay.
///
/// Newer iOS versions move capacity counters under `IOPMPowerSource.BatteryData`
/// and publish battery temperature under `AppleSmartBatteryPack.BatteryData.Temperature`.
pub async fn query_battery<S>(stream: &mut S) -> Result<BatteryDiagnostics, DiagnosticsError>
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    let io_registry = query_ioregistry(stream, "IOPMPowerSource").await?;
    let mut battery: BatteryDiagnostics = plist::from_value(&io_registry)?;
    if let Some(dict) = io_registry.as_dictionary() {
        merge_battery_data_fields(&mut battery, dict);
    }
    if battery.temperature.is_none() {
        if let Some(pack) = query_optional_ioregistry(stream, "AppleSmartBatteryPack").await? {
            battery.temperature = extract_pack_temperature(&pack);
        }
    }
    Ok(battery)
}

fn dict_i64(dict: &plist::Dictionary, key: &str) -> Option<i64> {
    dict.get(key).and_then(plist::Value::as_signed_integer)
}

fn dict_u64(dict: &plist::Dictionary, key: &str) -> Option<u64> {
    dict.get(key).and_then(plist::Value::as_unsigned_integer)
}

fn merge_battery_data_fields(battery: &mut BatteryDiagnostics, io_registry: &plist::Dictionary) {
    if let Some(battery_data) = io_registry
        .get("BatteryData")
        .and_then(plist::Value::as_dictionary)
    {
        battery.instant_amperage = battery
            .instant_amperage
            .or_else(|| dict_i64(battery_data, "InstantAmperage"));
        battery.amperage = battery
            .amperage
            .or_else(|| dict_i64(battery_data, "Amperage"));
        battery.temperature = battery
            .temperature
            .or_else(|| dict_i64(battery_data, "Temperature"));
        battery.voltage = battery
            .voltage
            .or_else(|| dict_i64(battery_data, "Voltage"));
        battery.current_capacity = battery
            .current_capacity
            .or_else(|| dict_i64(battery_data, "CurrentCapacity"));
        battery.design_capacity = battery
            .design_capacity
            .or_else(|| dict_u64(battery_data, "DesignCapacity"));
        battery.nominal_charge_capacity = battery
            .nominal_charge_capacity
            .or_else(|| dict_u64(battery_data, "NominalChargeCapacity"));
        battery.absolute_capacity = battery
            .absolute_capacity
            .or_else(|| dict_u64(battery_data, "AbsoluteCapacity"));
        battery.apple_raw_current_capacity = battery
            .apple_raw_current_capacity
            .or_else(|| dict_u64(battery_data, "AppleRawCurrentCapacity"));
        battery.apple_raw_max_capacity = battery
            .apple_raw_max_capacity
            .or_else(|| dict_u64(battery_data, "AppleRawMaxCapacity"));
        battery.cycle_count = battery
            .cycle_count
            .or_else(|| dict_u64(battery_data, "CycleCount"));
    }
    // Some iOS devices/versions omit `InstantAmperage` in both `IOPMPowerSource`
    // and `BatteryData` and only expose `Amperage`.
    battery.instant_amperage = battery.instant_amperage.or(battery.amperage);
}

fn extract_pack_temperature(pack: &plist::Dictionary) -> Option<i64> {
    pack.get("BatteryData")
        .and_then(plist::Value::as_dictionary)
        .and_then(|battery_data| dict_i64(battery_data, "Temperature"))
        .or_else(|| dict_i64(pack, "Temperature"))
}

async fn query_optional_ioregistry<S>(
    stream: &mut S,
    entry_class: &str,
) -> Result<Option<plist::Dictionary>, DiagnosticsError>
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    send_plist(
        stream,
        &IoRegistryRequest {
            request: "IORegistry",
            entry_class: Some(entry_class),
            entry_name: None,
            current_plane: None,
        },
    )
    .await?;

    let response = recv_response_dict(stream).await?;
    let Some(diagnostics) = response.get("Diagnostics").cloned() else {
        if response.get("Status").and_then(plist::Value::as_string) == Some("Success") {
            return Ok(None);
        }
        return Err(missing_diagnostics_error(&response));
    };
    let dict = diagnostics.into_dictionary().ok_or_else(|| {
        DiagnosticsError::Protocol("diagnostics payload was not a dictionary".into())
    })?;
    let Some(io_registry) = dict.get("IORegistry").cloned() else {
        return Ok(None);
    };
    match io_registry {
        plist::Value::Dictionary(reg) => Ok(Some(reg)),
        _ => Err(DiagnosticsError::Protocol(
            "diagnostics IORegistry payload was not a dictionary".into(),
        )),
    }
}

/// Query an arbitrary IORegistry entry class exposed by diagnostics_relay.
pub async fn query_ioregistry<S>(
    stream: &mut S,
    entry_class: &str,
) -> Result<plist::Value, DiagnosticsError>
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    query_ioregistry_with(stream, IoRegistryQuery::by_class(entry_class)).await
}

pub async fn query_ioregistry_with<S>(
    stream: &mut S,
    query: IoRegistryQuery<'_>,
) -> Result<plist::Value, DiagnosticsError>
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    if query.entry_class.is_none() && query.entry_name.is_none() {
        return Err(DiagnosticsError::Protocol(
            "IORegistry query requires EntryClass or EntryName".into(),
        ));
    }

    send_plist(
        stream,
        &IoRegistryRequest {
            request: "IORegistry",
            entry_class: query.entry_class,
            entry_name: query.entry_name,
            current_plane: query.current_plane,
        },
    )
    .await?;

    let response = recv_response_dict(stream).await?;
    let diagnostics = extract_diagnostics_payload(&response)?;
    let dict = diagnostics.into_dictionary().ok_or_else(|| {
        DiagnosticsError::Protocol("diagnostics payload was not a dictionary".into())
    })?;
    let io_registry = dict
        .get("IORegistry")
        .cloned()
        .ok_or_else(|| DiagnosticsError::Protocol("diagnostics missing IORegistry".into()))?;
    Ok(io_registry)
}

/// Reboot the device.
pub async fn reboot<S>(stream: &mut S) -> Result<(), DiagnosticsError>
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct Request {
        request: &'static str,
    }
    send_plist(stream, &Request { request: "Restart" }).await?;
    // A successful restart tears the connection down, often before the ack
    // arrives, so EOF here means the request was accepted — not that it failed.
    match recv_plist_raw(stream).await {
        Ok(_) => Ok(()),
        Err(DiagnosticsError::Io(err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => Ok(()),
        Err(err) => Err(err),
    }
}

/// Shut down the device.
pub async fn shutdown<S>(stream: &mut S) -> Result<(), DiagnosticsError>
where
    S: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct Request {
        request: &'static str,
        wait_for_disconnect: bool,
        display_fail: bool,
        display_pass: bool,
    }
    send_plist(
        stream,
        &Request {
            request: "Shutdown",
            wait_for_disconnect: true,
            display_fail: true,
            display_pass: true,
        },
    )
    .await?;
    // Match diagnostics_relay's contract: a successful shutdown is proven by
    // the Success plist response. EOF is not an acknowledgement; accepting it
    // would report success for a dropped request or a transport failure.
    let response = recv_plist_raw(stream).await?;
    let response: plist::Value = plist::from_bytes(&response)?;
    let status = response
        .as_dictionary()
        .and_then(|dict| dict.get("Status"))
        .and_then(plist::Value::as_string);
    if status == Some("Success") {
        Ok(())
    } else {
        Err(DiagnosticsError::Protocol(format!(
            "could not shutdown, response: {}",
            render_plist_value(&response)
        )))
    }
}

// ── plist framing ──────────────────────────────────────────────────────────────

async fn send_plist<S, T>(stream: &mut S, value: &T) -> Result<(), DiagnosticsError>
where
    S: AsyncWrite + Unpin + ?Sized,
    T: Serialize,
{
    let mut buf = Vec::new();
    plist::to_writer_xml(&mut buf, value)?;
    stream.write_all(&(buf.len() as u32).to_be_bytes()).await?;
    stream.write_all(&buf).await?;
    stream.flush().await?;
    Ok(())
}

async fn recv_plist_raw<S>(stream: &mut S) -> Result<Vec<u8>, DiagnosticsError>
where
    S: AsyncRead + Unpin + ?Sized,
{
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    // Guard against DoS via enormous length field (max 4 MiB)
    const MAX_PLIST_SIZE: usize = 4 * 1024 * 1024;
    if len > MAX_PLIST_SIZE {
        return Err(DiagnosticsError::Protocol(format!(
            "plist length {len} exceeds max {MAX_PLIST_SIZE}"
        )));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}

async fn recv_response_dict<S>(stream: &mut S) -> Result<plist::Dictionary, DiagnosticsError>
where
    S: AsyncRead + Unpin + ?Sized,
{
    let data = recv_plist_raw(stream).await?;
    let value: plist::Value = plist::from_bytes(&data)?;
    value.into_dictionary().ok_or_else(|| {
        DiagnosticsError::Protocol("diagnostics response payload was not a dictionary".into())
    })
}

fn extract_diagnostics_payload(
    response: &plist::Dictionary,
) -> Result<plist::Value, DiagnosticsError> {
    response
        .get("Diagnostics")
        .cloned()
        .ok_or_else(|| missing_diagnostics_error(response))
}

fn missing_diagnostics_error(response: &plist::Dictionary) -> DiagnosticsError {
    let status = response
        .get("Status")
        .and_then(plist::Value::as_string)
        .map(|value| format!(" (Status={value})"))
        .unwrap_or_default();
    let rendered = render_plist_value(&plist::Value::Dictionary(response.clone()));
    DiagnosticsError::Protocol(format!(
        "diagnostics response missing Diagnostics{status}: {rendered}"
    ))
}

fn render_plist_value(value: &plist::Value) -> String {
    serde_json::to_string(&plist_to_json(value))
        .unwrap_or_else(|_| "<failed to render plist value>".to_string())
}

fn plist_to_json(value: &plist::Value) -> serde_json::Value {
    plist_json::to_json(value, PlistJsonPolicy::new(DataEncoding::NumericArray))
}

fn extract_mobile_gestalt_payload(
    diagnostics: plist::Value,
) -> Result<plist::Value, DiagnosticsError> {
    let Some(dict) = diagnostics.as_dictionary() else {
        return Ok(diagnostics);
    };

    let Some(mobile_gestalt) = dict.get("MobileGestalt") else {
        return Ok(diagnostics);
    };

    let mut inner = mobile_gestalt.as_dictionary().cloned().ok_or_else(|| {
        DiagnosticsError::Protocol("MobileGestalt payload was not a dictionary".into())
    })?;

    if let Some(status) = inner.get("Status").and_then(|value| value.as_string()) {
        match status {
            "Success" => {
                inner.remove("Status");
            }
            "MobileGestaltDeprecated" => {
                return Err(DiagnosticsError::Deprecated(
                    "diagnostics relay reports MobileGestaltDeprecated on this OS".into(),
                ));
            }
            other => {
                return Err(DiagnosticsError::Protocol(format!(
                    "unexpected MobileGestalt status: {other}"
                )));
            }
        }
    }

    Ok(plist::Value::Dictionary(inner))
}

#[cfg(test)]
mod tests {
    use crate::test_util::MockStream;

    use super::*;

    #[tokio::test]
    async fn query_mobile_gestalt_uses_mobile_gestalt_keys_field() {
        let mut stream =
            MockStream::with_response(plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Diagnostics".to_string(),
                plist::Value::Dictionary(plist::Dictionary::new()),
            )])));

        let _ = query_mobile_gestalt(&mut stream, &["ProductVersion"])
            .await
            .unwrap();

        let len = u32::from_be_bytes(stream.written[..4].try_into().unwrap()) as usize;
        let payload = &stream.written[4..4 + len];
        let dict: plist::Dictionary = plist::from_bytes(payload).unwrap();
        assert_eq!(dict["Request"].as_string(), Some("MobileGestalt"));
        let keys = dict["MobileGestaltKeys"].as_array().unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].as_string(), Some("ProductVersion"));
        assert!(!dict.contains_key("Keys"));
    }

    #[tokio::test]
    async fn query_mobile_gestalt_returns_diagnostics_payload() {
        let mut stream =
            MockStream::with_response(plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Diagnostics".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "ProductVersion".to_string(),
                    plist::Value::String("26.0".into()),
                )])),
            )])));

        let value = query_mobile_gestalt(&mut stream, &["ProductVersion"])
            .await
            .unwrap();
        let dict = value.into_dictionary().unwrap();
        assert_eq!(dict["ProductVersion"].as_string(), Some("26.0"));
    }

    #[tokio::test]
    async fn query_mobile_gestalt_strips_nested_success_status() {
        let mut stream =
            MockStream::with_response(plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Diagnostics".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "MobileGestalt".to_string(),
                    plist::Value::Dictionary(plist::Dictionary::from_iter([
                        ("Status".to_string(), plist::Value::String("Success".into())),
                        (
                            "ProductVersion".to_string(),
                            plist::Value::String("26.0".into()),
                        ),
                    ])),
                )])),
            )])));

        let value = query_mobile_gestalt(&mut stream, &["ProductVersion"])
            .await
            .unwrap();
        let dict = value.into_dictionary().unwrap();
        assert_eq!(dict["ProductVersion"].as_string(), Some("26.0"));
        assert!(!dict.contains_key("Status"));
    }

    #[tokio::test]
    async fn query_mobile_gestalt_returns_deprecated_error() {
        let mut stream =
            MockStream::with_response(plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Diagnostics".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "MobileGestalt".to_string(),
                    plist::Value::Dictionary(plist::Dictionary::from_iter([(
                        "Status".to_string(),
                        plist::Value::String("MobileGestaltDeprecated".into()),
                    )])),
                )])),
            )])));

        let err = query_mobile_gestalt(&mut stream, &["ProductVersion"])
            .await
            .unwrap_err();
        assert!(matches!(err, DiagnosticsError::Deprecated(_)));
        assert!(err.to_string().contains("deprecated"));
    }

    #[tokio::test]
    async fn query_all_values_sends_all_request_and_returns_diagnostics_payload() {
        let mut stream =
            MockStream::with_response(plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Diagnostics".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "GasGauge".to_string(),
                    plist::Value::Dictionary(plist::Dictionary::from_iter([(
                        "CycleCount".to_string(),
                        plist::Value::Integer(315.into()),
                    )])),
                )])),
            )])));

        let value = query_all_values(&mut stream).await.unwrap();
        let dict = value.into_dictionary().unwrap();
        assert!(dict.contains_key("GasGauge"));

        let len = u32::from_be_bytes(stream.written[..4].try_into().unwrap()) as usize;
        let payload = &stream.written[4..4 + len];
        let dict: plist::Dictionary = plist::from_bytes(payload).unwrap();
        assert_eq!(dict["Request"].as_string(), Some("All"));
    }

    #[tokio::test]
    async fn query_battery_sends_ioregistry_request_for_power_source() {
        let mut stream = MockStream::with_responses(vec![
            plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Diagnostics".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "IORegistry".to_string(),
                    plist::Value::Dictionary(plist::Dictionary::new()),
                )])),
            )])),
            plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Status".to_string(),
                plist::Value::String("Success".into()),
            )])),
        ]);

        let battery = query_battery(&mut stream).await.unwrap();
        assert_eq!(battery.temperature, None);

        let first_len = u32::from_be_bytes(stream.written[..4].try_into().unwrap()) as usize;
        let first_payload = &stream.written[4..4 + first_len];
        let first_dict: plist::Dictionary = plist::from_bytes(first_payload).unwrap();
        assert_eq!(first_dict["Request"].as_string(), Some("IORegistry"));
        assert_eq!(
            first_dict["EntryClass"].as_string(),
            Some("IOPMPowerSource")
        );

        let second_offset = 4 + first_len;
        let second_len = u32::from_be_bytes(
            stream.written[second_offset..second_offset + 4]
                .try_into()
                .unwrap(),
        ) as usize;
        let second_payload = &stream.written[second_offset + 4..second_offset + 4 + second_len];
        let second_dict: plist::Dictionary = plist::from_bytes(second_payload).unwrap();
        assert_eq!(second_dict["Request"].as_string(), Some("IORegistry"));
        assert_eq!(
            second_dict["EntryClass"].as_string(),
            Some("AppleSmartBatteryPack")
        );
    }

    #[tokio::test]
    async fn query_battery_extracts_ioregistry_payload() {
        let mut stream =
            MockStream::with_response(plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Diagnostics".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "IORegistry".to_string(),
                    plist::Value::Dictionary(plist::Dictionary::from_iter([
                        (
                            "CurrentCapacity".to_string(),
                            plist::Value::Integer(82.into()),
                        ),
                        (
                            "Temperature".to_string(),
                            plist::Value::Integer(2980.into()),
                        ),
                        ("IsCharging".to_string(), plist::Value::Boolean(true)),
                        ("CycleCount".to_string(), plist::Value::Integer(315.into())),
                    ])),
                )])),
            )])));

        let battery = query_battery(&mut stream).await.unwrap();
        assert_eq!(battery.current_capacity, Some(82));
        assert_eq!(battery.temperature, Some(2980));
        assert_eq!(battery.is_charging, Some(true));
        assert_eq!(battery.cycle_count, Some(315));
    }

    #[tokio::test]
    async fn query_battery_backfills_newer_ios_battery_data_and_smart_battery_pack_temperature() {
        let stream = MockStream::with_responses(vec![
            plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Diagnostics".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "IORegistry".to_string(),
                    plist::Value::Dictionary(plist::Dictionary::from_iter([
                        ("Voltage".to_string(), plist::Value::Integer(4302.into())),
                        (
                            "InstantAmperage".to_string(),
                            plist::Value::Integer(336.into()),
                        ),
                        (
                            "CurrentCapacity".to_string(),
                            plist::Value::Integer(97.into()),
                        ),
                        ("IsCharging".to_string(), plist::Value::Boolean(true)),
                        ("CycleCount".to_string(), plist::Value::Integer(1262.into())),
                        (
                            "BatteryData".to_string(),
                            plist::Value::Dictionary(plist::Dictionary::from_iter([
                                (
                                    "DesignCapacity".to_string(),
                                    plist::Value::Integer(4395.into()),
                                ),
                                (
                                    "NominalChargeCapacity".to_string(),
                                    plist::Value::Integer(3557.into()),
                                ),
                                (
                                    "AbsoluteCapacity".to_string(),
                                    plist::Value::Integer(3449.into()),
                                ),
                                (
                                    "AppleRawCurrentCapacity".to_string(),
                                    plist::Value::Integer(3381.into()),
                                ),
                                (
                                    "AppleRawMaxCapacity".to_string(),
                                    plist::Value::Integer(3626.into()),
                                ),
                                ("FullyCharged".to_string(), plist::Value::Integer(0.into())),
                            ])),
                        ),
                    ])),
                )])),
            )])),
            plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Diagnostics".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "IORegistry".to_string(),
                    plist::Value::Dictionary(plist::Dictionary::from_iter([(
                        "BatteryData".to_string(),
                        plist::Value::Dictionary(plist::Dictionary::from_iter([
                            (
                                "Temperature".to_string(),
                                plist::Value::Integer(3050.into()),
                            ),
                            (
                                "VirtualTemperature".to_string(),
                                plist::Value::Integer(3039.into()),
                            ),
                        ])),
                    )])),
                )])),
            )])),
        ]);

        let mut client = DiagnosticsClient::new(stream);
        client.set_operation_timeout(Some(Duration::from_secs(5)));
        let battery = client.query_battery().await.unwrap();

        assert!(client.is_usable());
        assert_eq!(battery.voltage, Some(4302));
        assert_eq!(battery.instant_amperage, Some(336));
        assert_eq!(battery.temperature, Some(3050));
        assert_eq!(battery.current_capacity, Some(97));
        assert_eq!(battery.is_charging, Some(true));
        assert_eq!(battery.cycle_count, Some(1262));
        assert_eq!(battery.design_capacity, Some(4395));
        assert_eq!(battery.nominal_charge_capacity, Some(3557));
        assert_eq!(battery.absolute_capacity, Some(3449));
        assert_eq!(battery.apple_raw_current_capacity, Some(3381));
        assert_eq!(battery.apple_raw_max_capacity, Some(3626));
        assert_eq!(battery.effective_amperage(), Some(336));
    }

    #[tokio::test]
    async fn query_battery_falls_back_to_top_level_and_battery_data_amperage() {
        // 1. Top-level Amperage only (no InstantAmperage, no BatteryData)
        let mut stream =
            MockStream::with_response(plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Diagnostics".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "IORegistry".to_string(),
                    plist::Value::Dictionary(plist::Dictionary::from_iter([
                        ("Voltage".to_string(), plist::Value::Integer(4150.into())),
                        ("Amperage".to_string(), plist::Value::Integer((-420).into())),
                        (
                            "Temperature".to_string(),
                            plist::Value::Integer(3010.into()),
                        ),
                    ])),
                )])),
            )])));
        let battery = query_battery(&mut stream).await.unwrap();
        assert_eq!(battery.amperage, Some(-420));
        assert_eq!(battery.instant_amperage, Some(-420));
        assert_eq!(battery.effective_amperage(), Some(-420));

        // 2. BatteryData.Amperage only (no top-level InstantAmperage or Amperage)
        let mut stream =
            MockStream::with_response(plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Diagnostics".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "IORegistry".to_string(),
                    plist::Value::Dictionary(plist::Dictionary::from_iter([
                        ("Voltage".to_string(), plist::Value::Integer(4100.into())),
                        (
                            "Temperature".to_string(),
                            plist::Value::Integer(2990.into()),
                        ),
                        (
                            "BatteryData".to_string(),
                            plist::Value::Dictionary(plist::Dictionary::from_iter([(
                                "Amperage".to_string(),
                                plist::Value::Integer((-380).into()),
                            )])),
                        ),
                    ])),
                )])),
            )])));
        let battery = query_battery(&mut stream).await.unwrap();
        assert_eq!(battery.amperage, Some(-380));
        assert_eq!(battery.instant_amperage, Some(-380));
        assert_eq!(battery.effective_amperage(), Some(-380));

        // 3. BatteryData.InstantAmperage takes precedence over top-level Amperage
        let mut stream =
            MockStream::with_response(plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Diagnostics".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "IORegistry".to_string(),
                    plist::Value::Dictionary(plist::Dictionary::from_iter([
                        ("Voltage".to_string(), plist::Value::Integer(4180.into())),
                        ("Amperage".to_string(), plist::Value::Integer((-400).into())),
                        (
                            "Temperature".to_string(),
                            plist::Value::Integer(3000.into()),
                        ),
                        (
                            "BatteryData".to_string(),
                            plist::Value::Dictionary(plist::Dictionary::from_iter([(
                                "InstantAmperage".to_string(),
                                plist::Value::Integer((-520).into()),
                            )])),
                        ),
                    ])),
                )])),
            )])));
        let battery = query_battery(&mut stream).await.unwrap();
        assert_eq!(battery.amperage, Some(-400));
        assert_eq!(battery.instant_amperage, Some(-520));
        assert_eq!(battery.effective_amperage(), Some(-520));

        // 4. Direct deserialization of BatteryDiagnostics uses effective_amperage fallback
        let direct: BatteryDiagnostics =
            plist::from_value(&plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Amperage".to_string(),
                plist::Value::Integer((-250).into()),
            )])))
            .unwrap();
        assert_eq!(direct.instant_amperage, None);
        assert_eq!(direct.amperage, Some(-250));
        assert_eq!(direct.effective_amperage(), Some(-250));
    }

    #[tokio::test]
    async fn shutdown_sends_shutdown_request_and_accepts_success() {
        let mut stream =
            MockStream::with_response(plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Status".to_string(),
                plist::Value::String("Success".into()),
            )])));

        shutdown(&mut stream).await.unwrap();

        let len = u32::from_be_bytes(stream.written[..4].try_into().unwrap()) as usize;
        let payload = &stream.written[4..4 + len];
        let dict: plist::Dictionary = plist::from_bytes(payload).unwrap();
        assert_eq!(dict["Request"].as_string(), Some("Shutdown"));
        assert_eq!(dict["WaitForDisconnect"].as_boolean(), Some(true));
        assert_eq!(dict["DisplayFail"].as_boolean(), Some(true));
        assert_eq!(dict["DisplayPass"].as_boolean(), Some(true));
    }

    #[tokio::test]
    async fn shutdown_rejects_non_success_status() {
        let mut stream =
            MockStream::with_response(plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Status".to_string(),
                plist::Value::String("Failure".into()),
            )])));

        let error = shutdown(&mut stream).await.unwrap_err();
        assert!(
            matches!(error, DiagnosticsError::Protocol(message) if message.contains("could not shutdown"))
        );
    }

    #[tokio::test]
    async fn shutdown_rejects_eof_without_success_ack() {
        let mut stream = MockStream::eof();
        let error = shutdown(&mut stream).await.unwrap_err();
        assert!(
            matches!(error, DiagnosticsError::Io(error) if error.kind() == std::io::ErrorKind::UnexpectedEof)
        );
    }

    #[tokio::test]
    async fn query_ioregistry_returns_raw_ioregistry_payload() {
        let mut stream =
            MockStream::with_response(plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Diagnostics".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "IORegistry".to_string(),
                    plist::Value::Dictionary(plist::Dictionary::from_iter([(
                        "ProductName".to_string(),
                        plist::Value::String("iPhone".into()),
                    )])),
                )])),
            )])));

        let value = query_ioregistry(&mut stream, "IOPlatformExpertDevice")
            .await
            .unwrap();
        let dict = value.into_dictionary().unwrap();
        assert_eq!(dict["ProductName"].as_string(), Some("iPhone"));

        let len = u32::from_be_bytes(stream.written[..4].try_into().unwrap()) as usize;
        let payload = &stream.written[4..4 + len];
        let dict: plist::Dictionary = plist::from_bytes(payload).unwrap();
        assert_eq!(dict["Request"].as_string(), Some("IORegistry"));
        assert_eq!(
            dict["EntryClass"].as_string(),
            Some("IOPlatformExpertDevice")
        );
        assert!(!dict.contains_key("EntryName"));
        assert!(!dict.contains_key("CurrentPlane"));
    }

    #[tokio::test]
    async fn query_ioregistry_with_name_and_plane_encodes_optional_fields() {
        let mut stream =
            MockStream::with_response(plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Diagnostics".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "IORegistry".to_string(),
                    plist::Value::Dictionary(plist::Dictionary::new()),
                )])),
            )])));

        let _ = query_ioregistry_with(
            &mut stream,
            IoRegistryQuery {
                entry_class: None,
                entry_name: Some("device-tree"),
                current_plane: Some("IODeviceTree"),
            },
        )
        .await
        .unwrap();

        let len = u32::from_be_bytes(stream.written[..4].try_into().unwrap()) as usize;
        let payload = &stream.written[4..4 + len];
        let dict: plist::Dictionary = plist::from_bytes(payload).unwrap();
        assert_eq!(dict["Request"].as_string(), Some("IORegistry"));
        assert_eq!(dict["EntryName"].as_string(), Some("device-tree"));
        assert_eq!(dict["CurrentPlane"].as_string(), Some("IODeviceTree"));
        assert!(!dict.contains_key("EntryClass"));
    }

    #[tokio::test]
    async fn query_ioregistry_reports_status_when_diagnostics_are_missing() {
        let mut stream =
            MockStream::with_response(plist::Value::Dictionary(plist::Dictionary::from_iter([
                (
                    "Status".to_string(),
                    plist::Value::String("LookupFailed".into()),
                ),
                (
                    "Error".to_string(),
                    plist::Value::String("Entry not found".into()),
                ),
            ])));

        let err = query_ioregistry_with(
            &mut stream,
            IoRegistryQuery {
                entry_class: Some("IO80211Interface"),
                entry_name: None,
                current_plane: None,
            },
        )
        .await
        .unwrap_err();

        assert!(matches!(err, DiagnosticsError::Protocol(_)));
        let message = err.to_string();
        assert!(message.contains("LookupFailed"));
        assert!(message.contains("Entry not found"));
        assert!(message.contains("Diagnostics"));
    }

    #[tokio::test]
    async fn diagnostics_client_zero_budget_fails_without_io_and_retains_stream() {
        let stream = MockStream::eof();
        let mut client = DiagnosticsClient::new(stream);
        client.set_operation_timeout(Some(Duration::ZERO));
        assert!(client.is_usable());

        let err = client.query_all_values().await.unwrap_err();
        assert_eq!(crate::classify_error(&err), crate::ErrorClass::Timeout);
        assert!(client.is_usable());
        assert!(client.stream.is_some());
    }

    #[tokio::test]
    async fn diagnostics_client_query_success_keeps_stream_usable() {
        let stream =
            MockStream::with_response(plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Diagnostics".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "ProductVersion".to_string(),
                    plist::Value::String("26.0".into()),
                )])),
            )])));
        let mut client = DiagnosticsClient::new(stream);
        client.set_operation_timeout(Some(Duration::from_secs(5)));
        let val = client
            .query_mobile_gestalt(&["ProductVersion"])
            .await
            .unwrap();
        let dict = val.into_dictionary().unwrap();
        assert_eq!(dict["ProductVersion"].as_string(), Some("26.0"));
        assert!(client.is_usable());
        assert!(client.stream.is_some());
    }

    #[tokio::test]
    async fn diagnostics_client_reboot_accepts_eof_and_retires_stream() {
        let stream = MockStream::eof();
        let mut client = DiagnosticsClient::new(stream);
        client.set_operation_timeout(Some(Duration::from_secs(5)));
        client.reboot().await.unwrap();
        // Reboot is terminal even when accepting EOF
        assert!(!client.is_usable());
        assert!(client.stream.is_none());

        // Subsequent call fails because client is unusable
        let err = client.query_all_values().await.unwrap_err();
        assert!(matches!(err, DiagnosticsError::Protocol(msg) if msg.contains("unusable")));
    }

    #[tokio::test]
    async fn diagnostics_client_shutdown_accepts_success_and_retires_stream() {
        let stream =
            MockStream::with_response(plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Status".to_string(),
                plist::Value::String("Success".into()),
            )])));
        let mut client = DiagnosticsClient::new(stream);
        client.set_operation_timeout(Some(Duration::from_secs(5)));
        client.shutdown().await.unwrap();
        // Shutdown is terminal on success
        assert!(!client.is_usable());
        assert!(client.stream.is_none());
    }

    #[tokio::test]
    async fn diagnostics_client_progress_timeout_retires_stream() {
        let (client_side, mut server_side) = tokio::io::duplex(1024);
        let mut client = DiagnosticsClient::new(client_side);
        client.set_operation_timeout(Some(Duration::from_millis(50)));

        tokio::spawn(async move {
            // Read request header, then stall
            let mut buf = [0u8; 4];
            let _ = server_side.read_exact(&mut buf).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let err = client.query_all_values().await.unwrap_err();
        assert_eq!(crate::classify_error(&err), crate::ErrorClass::Timeout);
        assert!(!client.is_usable());
        assert!(client.stream.is_none());
    }
}

#[cfg(test)]
#[test]
fn plist_json_legacy_contract() {
    crate::plist_contract::check(
        plist_to_json(&crate::plist_contract::value()),
        serde_json::json!([0, 127, 255]),
        serde_json::json!([]),
        true,
    );
}
