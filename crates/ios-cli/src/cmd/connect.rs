use anyhow::{Context, Result};
use ios_core::{ConnectOptions, ConnectedDevice, TunMode};
use std::sync::{Mutex, OnceLock};

/// Global CLI connection overrides populated by top-level clap flags.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct CliConnectionOverrides {
    pub(crate) mobdev2: bool,
    pub(crate) mobdev2_host: Option<String>,
    pub(crate) remotepairing: bool,
    pub(crate) remotepairing_host: Option<String>,
    pub(crate) rsd: Option<(String, u16)>,
}

impl std::fmt::Debug for CliConnectionOverrides {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CliConnectionOverrides")
            .field("mobdev2", &self.mobdev2)
            .field(
                "mobdev2_host",
                &self
                    .mobdev2_host
                    .as_deref()
                    .map(ios_core::redaction::diagnostic_id),
            )
            .field("remotepairing", &self.remotepairing)
            .field(
                "remotepairing_host",
                &self
                    .remotepairing_host
                    .as_deref()
                    .map(ios_core::redaction::diagnostic_id),
            )
            .field(
                "rsd",
                &self
                    .rsd
                    .as_ref()
                    .map(|(host, _)| ios_core::redaction::diagnostic_id(host)),
            )
            .finish()
    }
}

static CLI_CONNECTION_OVERRIDES: OnceLock<Mutex<CliConnectionOverrides>> = OnceLock::new();

fn overrides_cell() -> &'static Mutex<CliConnectionOverrides> {
    CLI_CONNECTION_OVERRIDES.get_or_init(|| Mutex::new(CliConnectionOverrides::default()))
}

pub(crate) fn set_cli_connection_overrides(overrides: CliConnectionOverrides) {
    let mut guard = overrides_cell()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = overrides;
}

pub(crate) fn cli_connection_overrides() -> CliConnectionOverrides {
    overrides_cell()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Parse an RSD endpoint specification in `HOST:PORT`, `[IPV6]:PORT`, or `"HOST PORT"` form.
pub(crate) fn parse_rsd_endpoint(spec: &str) -> Result<(String, u16)> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        anyhow::bail!("RSD endpoint cannot be empty");
    }

    let (raw_host, raw_port) = if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((host, port)) = rest.split_once("]:") {
            (host, port)
        } else if let Some((host_bracketed, port)) = trimmed.split_once(char::is_whitespace) {
            let host = host_bracketed
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .ok_or_else(|| anyhow::anyhow!("invalid bracketed IPv6 RSD endpoint"))?;
            (host, port.trim())
        } else {
            anyhow::bail!("RSD endpoint requires a port (expected [IPV6]:PORT or \"HOST PORT\")");
        }
    } else if let Some((host, port)) = trimmed.split_once(char::is_whitespace) {
        let rest = port.trim();
        if rest.is_empty() || rest.contains(char::is_whitespace) {
            anyhow::bail!("RSD endpoint requires exactly one host and one port");
        }
        (host, rest)
    } else {
        let colon_count = trimmed.bytes().filter(|b| *b == b':').count();
        if colon_count == 1 {
            trimmed
                .split_once(':')
                .ok_or_else(|| anyhow::anyhow!("invalid RSD endpoint"))?
        } else {
            anyhow::bail!(
                "RSD endpoint requires a port (use HOST:PORT, [IPV6]:PORT, or \"HOST PORT\")"
            );
        }
    };

    let host = raw_host.trim();
    if host.is_empty() {
        anyhow::bail!("RSD host cannot be empty");
    }
    let port: u16 = raw_port
        .trim()
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid RSD port: {e}"))?;
    if port == 0 {
        anyhow::bail!("RSD port must be at least 1");
    }
    Ok((host.to_string(), port))
}

/// Resolve a device UDID from an explicit flag or active global connection overrides.
pub(crate) async fn resolve_override_udid(explicit_udid: Option<String>) -> Result<Option<String>> {
    if explicit_udid.is_some() {
        return Ok(explicit_udid);
    }

    let overrides = cli_connection_overrides();
    if let Some((host, port)) = overrides.rsd {
        let addr: std::net::IpAddr = host
            .parse()
            .map_err(|e| anyhow::anyhow!("--rsd requires an IP literal address: {e}"))?;
        let device = ConnectedDevice::connect_direct_rsd(addr, port).await?;
        return Ok(Some(device.info.udid));
    }
    if let Some(host) = overrides.remotepairing_host {
        let device =
            ios_core::connect_remote_pairing_host("", &host, userspace_options(false)).await?;
        return Ok(Some(device.info.udid));
    }
    if overrides.remotepairing {
        let device =
            ios_core::connect_remote_pairing_tunnel("", None, userspace_options(false)).await?;
        return Ok(Some(device.info.udid));
    }
    if let Some(host) = overrides.mobdev2_host {
        let device = ios_core::connect_mobdev2_host(None, &host, userspace_options(true)).await?;
        return Ok(Some(device.info.udid));
    }
    if overrides.mobdev2 {
        let devices = ios_core::discover_paired_mobdev2_devices().await?;
        return match devices.as_slice() {
            [only] => Ok(Some(only.udid.clone())),
            [] => Ok(None),
            many => anyhow::bail!(
                "multiple paired mobdev2 devices found ({}); specify --udid",
                many.len()
            ),
        };
    }

    Ok(None)
}

async fn try_existing_local_tunnel_rsd(udid: &str) -> Option<ConnectedDevice> {
    let connect = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        tokio::net::TcpStream::connect(("127.0.0.1", 49151u16)),
    )
    .await;
    if !matches!(connect, Ok(Ok(_))) {
        return None;
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_millis(250))
        .build()
        .ok()?;
    let resp = client
        .get("http://127.0.0.1:49151/tunnels")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = resp.bytes().await.ok()?;
    let entries: Vec<serde_json::Value> = serde_json::from_slice(&body).ok()?;
    let entry = entries
        .into_iter()
        .find(|entry| entry.get("udid").and_then(serde_json::Value::as_str) == Some(udid))?;
    if entry
        .get("userspaceTun")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    let address = entry.get("address")?.as_str()?;
    let port = u16::try_from(entry.get("rsdPort")?.as_u64()?).ok()?;
    let addr: std::net::IpAddr = address.parse().ok()?;
    ConnectedDevice::connect_direct_rsd(addr, port).await.ok()
}

async fn connect_with_overrides(udid: &str, skip_tunnel: bool) -> Result<ConnectedDevice> {
    let overrides = cli_connection_overrides();
    if !skip_tunnel {
        if let Some((host, port)) = overrides.rsd {
            let addr: std::net::IpAddr = host
                .parse()
                .map_err(|e| anyhow::anyhow!("--rsd requires an IP literal address: {e}"))?;
            return Ok(ConnectedDevice::connect_direct_rsd(addr, port).await?);
        }
    }
    if let Some(host) = overrides.remotepairing_host {
        return Ok(ios_core::connect_remote_pairing_host(
            udid,
            &host,
            userspace_options(skip_tunnel),
        )
        .await?);
    }
    if overrides.remotepairing && !skip_tunnel {
        return Ok(ios_core::connect_remote_pairing_tunnel(
            udid,
            None,
            userspace_options(skip_tunnel),
        )
        .await?);
    }
    if let Some(host) = overrides.mobdev2_host {
        let udid_opt = (!udid.is_empty()).then_some(udid);
        return Ok(
            ios_core::connect_mobdev2_host(udid_opt, &host, userspace_options(skip_tunnel)).await?,
        );
    }
    if overrides.mobdev2 {
        let devices = ios_core::discover_paired_mobdev2_devices().await?;
        let target = if udid.is_empty() {
            match devices.as_slice() {
                [only] => only.clone(),
                [] => anyhow::bail!("no paired mobdev2 devices found"),
                many => anyhow::bail!(
                    "multiple paired mobdev2 devices found ({}); specify --udid",
                    many.len()
                ),
            }
        } else {
            devices
                .into_iter()
                .find(|device| device.udid == udid)
                .ok_or_else(|| {
                    anyhow::Error::new(ios_core::CoreError::DeviceNotFound(udid.into()))
                })?
        };
        return Ok(ios_core::connect_tcp_lockdown_tunnel(
            &target.udid,
            &target.host,
            userspace_options(skip_tunnel),
        )
        .await?);
    }

    if !skip_tunnel && !udid.is_empty() {
        if let Some(device) = try_existing_local_tunnel_rsd(udid).await {
            return Ok(device);
        }
    }

    Ok(ios_core::connect(udid, userspace_options(skip_tunnel)).await?)
}

pub(crate) enum CommandDevice {
    Plain(Box<ConnectedDevice>),
    Scoped(Box<crate::cmd::tunnel::NativeConnection>),
}
impl std::ops::Deref for CommandDevice {
    type Target = ConnectedDevice;
    fn deref(&self) -> &ConnectedDevice {
        match self {
            Self::Plain(device) => device,
            Self::Scoped(device) => device,
        }
    }
}

pub(crate) async fn finite_service_operation<T>(
    budget: std::time::Duration,
    work: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    bounded_service_setup(budget, work).await
}

/// One setup clock covers selected-device discovery, lockdown session,
/// StartService, port connection and any service TLS handshake.
pub async fn connect_lockdown_service(
    udid: &str,
    service: &str,
    budget: std::time::Duration,
) -> Result<(ConnectedDevice, ios_core::device::ServiceStream)> {
    bounded_service_setup(budget, async {
        let device = connect_with_overrides(udid, true).await?;
        let stream = device.connect_service(service).await?;
        Ok((device, stream))
    })
    .await
}

async fn bounded_service_setup<T>(
    budget: std::time::Duration,
    work: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    if budget.is_zero() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "service setup budget is zero",
        )
        .into());
    }
    let deadline = tokio::time::Instant::now()
        .checked_add(budget)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "service setup deadline overflow",
            )
        })?;
    let result = tokio::time::timeout_at(deadline, Box::pin(work))
        .await
        .context("selected-device service setup deadline")?;
    match result {
        Ok(_) if tokio::time::Instant::now() >= deadline => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "late service setup completion",
        )
        .into()),
        result => result,
    }
}

pub fn userspace_options(skip_tunnel: bool) -> ConnectOptions {
    ConnectOptions {
        tun_mode: TunMode::Userspace,
        pair_record_path: None,
        skip_tunnel,
    }
}

pub async fn connect_lockdown_only(udid: &str) -> Result<ConnectedDevice> {
    bounded_service_setup(std::time::Duration::from_secs(30), async {
        connect_with_overrides(udid, true).await
    })
    .await
    .with_context(|| format!("failed to connect {udid} through lockdown"))
}

pub async fn connect_userspace_tunnel(udid: &str) -> Result<ConnectedDevice> {
    bounded_service_setup(std::time::Duration::from_secs(30), async {
        connect_with_overrides(udid, false).await
    })
    .await
    .with_context(|| format!("failed to establish userspace tunnel for {udid}"))
}

pub async fn probe_product_version(udid: &str) -> Result<semver::Version> {
    bounded_service_setup(std::time::Duration::from_secs(30), async {
        let device = connect_with_overrides(udid, true)
            .await
            .context("failed to connect device for product version probe")?;
        device.product_version().await.map_err(Into::into)
    })
    .await
}

pub async fn connect_by_ios_major(
    udid: &str,
    requires_tunnel: impl FnOnce(u64) -> bool,
) -> Result<(ConnectedDevice, semver::Version)> {
    bounded_service_setup(std::time::Duration::from_secs(30), async {
        if cli_connection_overrides().rsd.is_some() {
            // Direct RSD endpoints are iOS 17+ and do not carry lockdown pair records.
            let device = connect_userspace_tunnel(udid).await?;
            return Ok((device, semver::Version::new(17, 0, 0)));
        }
        let version = probe_product_version(udid).await?;
        let device = if requires_tunnel(version.major) {
            connect_userspace_tunnel(udid).await?
        } else {
            connect_lockdown_only(udid).await?
        };
        Ok((device, version))
    })
    .await
}

#[cfg(test)]
mod setup_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    #[tokio::test(start_paused = true)]
    async fn setup_clock_includes_send_and_reply_and_drops_original_transport() {
        let (stream, mut peer) = tokio::io::duplex(1024);
        let started = tokio::time::Instant::now();
        let error = bounded_service_setup(std::time::Duration::from_millis(100), async move {
            let mut stream = stream;
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            stream.write_all(b"StartService").await?;
            stream.read_u8().await?;
            Ok(())
        })
        .await
        .unwrap_err();
        assert_eq!(started.elapsed(), std::time::Duration::from_millis(100));
        assert!(error.chain().any(|e| e.is::<tokio::time::error::Elapsed>()));
        let mut sent = Vec::new();
        peer.read_to_end(&mut sent).await.unwrap();
        assert_eq!(sent, b"StartService");
    }
    #[tokio::test]
    async fn zero_setup_does_not_poll_and_caller_drop_releases_owned_transport() {
        let polled = std::sync::atomic::AtomicBool::new(false);
        assert!(bounded_service_setup(std::time::Duration::ZERO, async {
            polled.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        })
        .await
        .is_err());
        assert!(!polled.load(std::sync::atomic::Ordering::SeqCst));
        let (stream, mut peer) = tokio::io::duplex(8);
        {
            let setup = bounded_service_setup(std::time::Duration::from_secs(1), async move {
                let mut stream = stream;
                stream.write_all(b"partial").await?;
                stream.read_u8().await?;
                Ok(())
            });
            tokio::pin!(setup);
            tokio::select! {result=&mut setup=>panic!("unexpected {result:?}"),read=peer.read_u8()=>{read.unwrap();}}
        }
        let mut remaining = Vec::new();
        peer.read_to_end(&mut remaining).await.unwrap();
        assert_eq!(remaining, b"artial");
    }

    #[test]
    fn parse_rsd_endpoint_accepts_host_port_bracketed_ipv6_and_space_form() {
        assert_eq!(
            parse_rsd_endpoint("192.168.1.5:58783").unwrap(),
            ("192.168.1.5".into(), 58783)
        );
        assert_eq!(
            parse_rsd_endpoint("[fd00::1]:58783").unwrap(),
            ("fd00::1".into(), 58783)
        );
        assert_eq!(
            parse_rsd_endpoint("[fe80::1%en0]:58783").unwrap(),
            ("fe80::1%en0".into(), 58783)
        );
        assert_eq!(
            parse_rsd_endpoint("fd00::1 58783").unwrap(),
            ("fd00::1".into(), 58783)
        );
        assert_eq!(
            parse_rsd_endpoint("[fd00::2] 60000").unwrap(),
            ("fd00::2".into(), 60000)
        );
        assert_eq!(
            parse_rsd_endpoint("127.0.0.1 58783").unwrap(),
            ("127.0.0.1".into(), 58783)
        );

        for invalid in [
            "",
            "   ",
            "fd00::1",
            "127.0.0.1:0",
            "[fd00::1]:abc",
            ":58783",
            "a b c",
        ] {
            assert!(
                parse_rsd_endpoint(invalid).is_err(),
                "expected error for {invalid:?}"
            );
        }
    }

    #[test]
    fn cli_connection_overrides_roundtrip_and_redact_debug() {
        static TEST_LOCK: Mutex<()> = Mutex::new(());
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());

        let original = cli_connection_overrides();
        let next = CliConnectionOverrides {
            mobdev2: true,
            mobdev2_host: Some("10.0.0.1".into()),
            remotepairing: true,
            remotepairing_host: Some("fd00::abcd".into()),
            rsd: Some(("fd00::1234".into(), 58783)),
        };
        set_cli_connection_overrides(next.clone());
        assert_eq!(cli_connection_overrides(), next);

        let debug = format!("{next:?} {next:#?}");
        for secret in ["10.0.0.1", "fd00::abcd", "fd00::1234", "58783"] {
            assert!(!debug.contains(secret));
        }

        set_cli_connection_overrides(original);
    }
}
