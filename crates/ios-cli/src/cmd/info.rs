use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use ios_core::plist_json::{self, DataEncoding, PlistJsonPolicy};
use ios_core::TunMode;
use ios_core::{connect, ConnectOptions};

const AMFI_DOMAIN: &str = "com.apple.security.mac.amfi";
const DEVELOPER_MODE_STATUS_KEY: &str = "DeveloperModeStatus";
const DEFAULT_STREAM_TIMEOUT_SECS: u64 = 30;

#[derive(clap::Args)]
pub struct InfoCmd {
    #[command(subcommand)]
    sub: Option<InfoSub>,
    #[arg(long, help = "Lockdown domain to query")]
    domain: Option<String>,
    #[arg(long, help = "Lockdown key to query")]
    key: Option<String>,
}

#[derive(Debug, clap::Subcommand)]
enum InfoSub {
    /// Show display information
    Display(InfoDisplayArgs),
    /// Show CoreDevice lock state
    LockState,
    /// Show full CoreDevice device information
    DeviceInfo,
    /// Show CoreDevice hardware signing/auth listing identifiers
    AuthIdentifiers,
    /// Stream CoreDevice StandBy and lock-screen visibility updates
    Standby(InfoStreamArgs),
    /// Inspect or stream CoreDevice motion capabilities and sensors
    Motion(InfoMotionArgs),
    /// Show standard lockdown information
    Lockdown(InfoLockdownArgs),
}

#[derive(Debug, Clone, clap::Args)]
struct InfoDisplayArgs {
    #[arg(long, help = "Use CoreDevice deviceinfo instead of diagnostics relay")]
    coredevice: bool,
    #[arg(long, help = "Stream CoreDevice displayinfoupdates snapshots")]
    stream: bool,
    #[arg(
        long,
        help = "Maximum number of streamed updates to print (defaults to 1 when --timeout-secs is omitted)"
    )]
    count: Option<usize>,
    #[arg(long, help = "Stop streaming after this many seconds")]
    timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, clap::Args)]
struct InfoStreamArgs {
    #[arg(
        long,
        help = "Maximum number of streamed updates to print (defaults to 1 when --timeout-secs is omitted)"
    )]
    count: Option<usize>,
    #[arg(long, help = "Stop streaming after this many seconds")]
    timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, clap::Args)]
struct InfoMotionArgs {
    #[command(subcommand)]
    sub: InfoMotionSub,
}

#[derive(Debug, Clone, clap::Subcommand)]
enum InfoMotionSub {
    /// Show which motion streams the device supports
    Capabilities,
    /// Stream CoreMotion device motion state updates
    State(InfoStreamArgs),
    /// Stream foldable hinge angle updates
    Hinge(InfoMotionStreamArgs),
    /// Stream device spatial orientation updates
    Spatial(InfoMotionStreamArgs),
}

#[derive(Debug, Clone, clap::Args)]
struct InfoMotionStreamArgs {
    #[arg(
        long,
        default_value_t = 1.0,
        help = "Minimum angle change in degrees before reporting"
    )]
    threshold_deg: f64,
    #[arg(long, default_value_t = 0.1, help = "Sample interval in seconds")]
    interval_secs: f64,
    #[arg(
        long,
        help = "Maximum number of streamed updates to print (defaults to 1 when --timeout-secs is omitted)"
    )]
    count: Option<usize>,
    #[arg(long, help = "Stop streaming after this many seconds")]
    timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, clap::Args)]
struct InfoLockdownArgs {
    #[arg(long, help = "Lockdown domain to query")]
    domain: Option<String>,
    #[arg(long, help = "Lockdown key to query")]
    key: Option<String>,
}

impl InfoCmd {
    pub async fn run(self, udid: Option<String>, json: bool) -> Result<()> {
        let udid = udid.ok_or_else(|| anyhow::anyhow!("--udid required for info"))?;

        let opts = ConnectOptions {
            tun_mode: TunMode::Userspace,
            pair_record_path: None,
            skip_tunnel: true,
        };
        let device = connect(&udid, opts).await?;

        if let Some(sub) = self.sub {
            match sub {
                InfoSub::Display(args) => {
                    if args.stream {
                        let (_device, mut client) = connect_deviceinfo_client(
                            &udid,
                            ios_core::deviceinfo::FEATURE_DISPLAY_INFO_UPDATES,
                            "CoreDevice display info updates are not supported by this device's DeveloperDiskImage (requires iOS 27+)",
                        )
                        .await?;
                        print_deviceinfo_stream(
                            client.display_info_updates(),
                            args.count,
                            args.timeout_secs,
                            json,
                        )
                        .await?;
                        return Ok(());
                    }
                    let summary = if args.coredevice {
                        let value = query_coredevice_info(&udid, CoreDeviceInfoKind::DisplayInfo)
                            .await
                            .context("CoreDevice display info failed")?;
                        summarize_coredevice_display_info(&value)
                    } else {
                        match query_diagnostics_display_info(&device).await {
                            Ok(value) => summarize_display_ioregistry(&value),
                            Err(diagnostics_err) => {
                                let value =
                                    query_coredevice_info(&udid, CoreDeviceInfoKind::DisplayInfo)
                                        .await
                                        .with_context(|| {
                                            format!(
                                                "diagnostics display info failed: {diagnostics_err}; CoreDevice fallback failed"
                                            )
                                        })?;
                                summarize_coredevice_display_info(&value)
                            }
                        }
                    };
                    if json {
                        crate::output::outln!("{}", serde_json::to_string_pretty(&summary)?);
                    } else {
                        print_display_summary(&summary)?;
                    }
                    return Ok(());
                }
                InfoSub::LockState => {
                    let value = query_coredevice_info(&udid, CoreDeviceInfoKind::LockState).await?;
                    print_coredevice_value(&value, json)?;
                    return Ok(());
                }
                InfoSub::DeviceInfo => {
                    let value =
                        query_coredevice_info(&udid, CoreDeviceInfoKind::DeviceInfo).await?;
                    print_coredevice_value(&value, json)?;
                    return Ok(());
                }
                InfoSub::AuthIdentifiers => {
                    let value =
                        query_coredevice_info(&udid, CoreDeviceInfoKind::AuthIdentifiers).await?;
                    print_coredevice_value(&value, json)?;
                    return Ok(());
                }
                InfoSub::Standby(args) => {
                    let (_device, mut client) = connect_deviceinfo_client(
                        &udid,
                        ios_core::deviceinfo::FEATURE_STREAM_STANDBY_STATE,
                        "CoreDevice StandBy state updates are not supported by this device's DeveloperDiskImage (requires iOS 27+)",
                    )
                    .await?;
                    print_deviceinfo_stream(
                        client.standby_state_updates(),
                        args.count,
                        args.timeout_secs,
                        json,
                    )
                    .await?;
                    return Ok(());
                }
                InfoSub::Motion(args) => {
                    match args.sub {
                        InfoMotionSub::Capabilities => {
                            let value = query_coredevice_info(
                                &udid,
                                CoreDeviceInfoKind::MotionCapabilities,
                            )
                            .await?;
                            print_coredevice_value(&value, json)?;
                        }
                        InfoMotionSub::State(stream_args) => {
                            let (_device, mut client) = connect_deviceinfo_client(
                                &udid,
                                ios_core::deviceinfo::FEATURE_MONITOR_MOTION,
                                "CoreDevice motion updates are not supported by this device's DeveloperDiskImage (requires iOS 27+)",
                            )
                            .await?;
                            print_deviceinfo_stream(
                                client.device_motion_state_updates(),
                                stream_args.count,
                                stream_args.timeout_secs,
                                json,
                            )
                            .await?;
                        }
                        InfoMotionSub::Hinge(stream_args) => {
                            validate_motion_stream_args(
                                stream_args.threshold_deg,
                                stream_args.interval_secs,
                            )?;
                            let (_device, mut client) = connect_deviceinfo_client(
                                &udid,
                                ios_core::deviceinfo::FEATURE_MONITOR_MOTION,
                                "CoreDevice hinge angle updates are not supported by this device's DeveloperDiskImage (requires iOS 27+)",
                            )
                            .await?;
                            print_deviceinfo_stream(
                                client.hinge_angle_updates(
                                    stream_args.threshold_deg.to_radians(),
                                    stream_args.interval_secs,
                                ),
                                stream_args.count,
                                stream_args.timeout_secs,
                                json,
                            )
                            .await?;
                        }
                        InfoMotionSub::Spatial(stream_args) => {
                            validate_motion_stream_args(
                                stream_args.threshold_deg,
                                stream_args.interval_secs,
                            )?;
                            let (_device, mut client) = connect_deviceinfo_client(
                                &udid,
                                ios_core::deviceinfo::FEATURE_MONITOR_MOTION,
                                "CoreDevice spatial orientation updates are not supported by this device's DeveloperDiskImage (requires iOS 27+)",
                            )
                            .await?;
                            print_deviceinfo_stream(
                                client.spatial_orientation_updates(
                                    stream_args.threshold_deg.to_radians(),
                                    stream_args.interval_secs,
                                ),
                                stream_args.count,
                                stream_args.timeout_secs,
                                json,
                            )
                            .await?;
                        }
                    }
                    return Ok(());
                }
                InfoSub::Lockdown(args) => {
                    let value = device
                        .lockdown_get_value_in_domain(args.domain.as_deref(), args.key.as_deref())
                        .await?;
                    if json {
                        crate::output::outln!(
                            "{}",
                            serde_json::to_string_pretty(&plist_to_json(&value))?
                        );
                    } else {
                        print_value(&value)?;
                    }
                    return Ok(());
                }
            }
        }

        if self.domain.is_some() || self.key.is_some() {
            let value = device
                .lockdown_get_value_in_domain(self.domain.as_deref(), self.key.as_deref())
                .await?;
            if json {
                crate::output::outln!("{}", serde_json::to_string_pretty(&plist_to_json(&value))?);
            } else {
                print_value(&value)?;
            }
            return Ok(());
        }

        // Fetch all lockdown values (key=None → returns full dict)
        let all = device.lockdown_get_value(None).await?;

        let get_str = |key: &str| -> String {
            all.as_dictionary()
                .and_then(|d| d.get(key))
                .and_then(|v| v.as_string())
                .unwrap_or("N/A")
                .to_string()
        };
        let get_bool = |key: &str| -> bool {
            all.as_dictionary()
                .and_then(|d| d.get(key))
                .and_then(|v| v.as_boolean())
                .unwrap_or(false)
        };

        let developer_mode = resolve_developer_mode_status(
            all.as_dictionary(),
            device
                .lockdown_get_value_in_domain(Some(AMFI_DOMAIN), Some(DEVELOPER_MODE_STATUS_KEY))
                .await
                .ok()
                .as_ref(),
        );

        if json {
            let mut map = serde_json::Map::new();
            if let Some(dict) = all.as_dictionary() {
                for (k, v) in dict {
                    let jv = plist_to_json(v);
                    map.insert(k.clone(), jv);
                }
            }
            crate::output::outln!("{}", serde_json::to_string_pretty(&map)?);
        } else {
            crate::output::outln!("DeviceName:       {}", get_str("DeviceName"));
            crate::output::outln!("ProductType:      {}", get_str("ProductType"));
            crate::output::outln!("ProductVersion:   {}", get_str("ProductVersion"));
            crate::output::outln!("BuildVersion:     {}", get_str("BuildVersion"));
            crate::output::outln!("HardwareModel:    {}", get_str("HardwareModel"));
            crate::output::outln!("SerialNumber:     {}", get_str("SerialNumber"));
            crate::output::outln!("UniqueDeviceID:   {}", get_str("UniqueDeviceID"));
            crate::output::outln!("CPUArchitecture:  {}", get_str("CPUArchitecture"));
            crate::output::outln!("DeviceColor:      {}", get_str("DeviceColor"));
            crate::output::outln!("WiFiAddress:      {}", get_str("WiFiAddress"));
            crate::output::outln!("BluetoothAddress: {}", get_str("BluetoothAddress"));
            crate::output::outln!(
                "DeveloperMode:    {}",
                developer_mode.unwrap_or_else(|| get_bool("DeveloperModeStatus"))
            );
        }
        Ok(())
    }
}

enum CoreDeviceInfoKind {
    DeviceInfo,
    DisplayInfo,
    LockState,
    AuthIdentifiers,
    MotionCapabilities,
}

async fn connect_deviceinfo_client(
    udid: &str,
    required_feature: &'static str,
    unsupported_message: &'static str,
) -> Result<(
    ios_core::device::ConnectedDevice,
    ios_core::deviceinfo::DeviceInfoClient,
)> {
    let device = connect(
        udid,
        ConnectOptions {
            tun_mode: TunMode::Userspace,
            pair_record_path: None,
            skip_tunnel: false,
        },
    )
    .await?;
    if device.rsd().map(|rsd| {
        rsd.resolved_feature_evidence(ios_core::deviceinfo::SERVICE_NAME, required_feature)
    }) == Some(ios_core::RsdFeatureEvidence::NotAdvertised)
    {
        return Err(crate::output::unsupported_cli_decision(unsupported_message));
    }
    let (xpc, metadata) = device
        .connect_xpc_service_with_metadata(ios_core::deviceinfo::SERVICE_NAME)
        .await?;
    let client = ios_core::deviceinfo::DeviceInfoClient::new_with_features(
        xpc,
        udid.to_string(),
        metadata.features,
    );
    Ok((device, client))
}

async fn query_diagnostics_display_info(
    device: &ios_core::device::ConnectedDevice,
) -> Result<plist::Value> {
    let stream = device
        .connect_service(ios_core::diagnostics::SERVICE_NAME)
        .await?;
    let mut client = ios_core::diagnostics::DiagnosticsClient::new(stream);
    client.set_operation_timeout(Some(std::time::Duration::from_secs(30)));
    Ok(client.query_ioregistry("IOMobileFramebuffer").await?)
}

async fn query_coredevice_info(udid: &str, kind: CoreDeviceInfoKind) -> Result<plist::Value> {
    let (required_feature, unsupported_message) = match kind {
        CoreDeviceInfoKind::DeviceInfo => (
            ios_core::deviceinfo::FEATURE_GET_DEVICE_INFO,
            "CoreDevice device info is not supported by this device's DeveloperDiskImage",
        ),
        CoreDeviceInfoKind::DisplayInfo => (
            ios_core::deviceinfo::FEATURE_GET_DISPLAY_INFO,
            "CoreDevice display info is not supported by this device's DeveloperDiskImage",
        ),
        CoreDeviceInfoKind::LockState => (
            ios_core::deviceinfo::FEATURE_GET_LOCKSTATE,
            "CoreDevice lock state is not supported by this device's DeveloperDiskImage",
        ),
        CoreDeviceInfoKind::AuthIdentifiers => (
            ios_core::deviceinfo::FEATURE_GET_AUTH_LISTING_IDENTIFIERS,
            "CoreDevice auth identifiers are not supported by this device's DeveloperDiskImage",
        ),
        CoreDeviceInfoKind::MotionCapabilities => (
            ios_core::deviceinfo::FEATURE_MONITOR_MOTION,
            "CoreDevice motion capabilities are not supported by this device's DeveloperDiskImage (requires iOS 27+)",
        ),
    };
    let (_device, mut client) =
        connect_deviceinfo_client(udid, required_feature, unsupported_message).await?;
    let output = match kind {
        CoreDeviceInfoKind::DeviceInfo => client.get_device_info().await?,
        CoreDeviceInfoKind::DisplayInfo => client.get_display_info().await?,
        CoreDeviceInfoKind::LockState => client.get_lockstate().await?,
        CoreDeviceInfoKind::AuthIdentifiers => client.get_auth_listing_identifiers().await?,
        CoreDeviceInfoKind::MotionCapabilities => client.get_motion_capabilities().await?,
    };
    Ok(ios_core::deviceinfo::xpc_value_to_plist(&output))
}

fn resolve_stream_bounds(
    count: Option<usize>,
    timeout_secs: Option<u64>,
) -> Result<(Option<usize>, std::time::Duration)> {
    if timeout_secs == Some(0) {
        bail!("--timeout-secs must be greater than 0");
    }
    let timeout =
        std::time::Duration::from_secs(timeout_secs.unwrap_or(DEFAULT_STREAM_TIMEOUT_SECS));
    let limit = match (count, timeout_secs) {
        (Some(limit), _) => Some(limit),
        (None, Some(_)) => None,
        (None, None) => Some(1),
    };
    Ok((limit, timeout))
}

fn validate_motion_stream_args(threshold_deg: f64, interval_secs: f64) -> Result<()> {
    if !threshold_deg.is_finite() || threshold_deg < 0.0 {
        bail!("--threshold-deg must be a finite number >= 0");
    }
    if !interval_secs.is_finite() || interval_secs <= 0.0 {
        bail!("--interval-secs must be a finite number > 0");
    }
    Ok(())
}

async fn print_deviceinfo_stream<S>(
    stream: S,
    count: Option<usize>,
    timeout_secs: Option<u64>,
    json: bool,
) -> Result<()>
where
    S: futures_util::Stream<
        Item = std::result::Result<ios_core::XpcValue, ios_core::deviceinfo::DeviceInfoError>,
    >,
{
    let (limit, budget) = resolve_stream_bounds(count, timeout_secs)?;
    if limit == Some(0) {
        return Ok(());
    }
    let mut stream = std::pin::pin!(stream);
    let mut seen = 0usize;
    if let Ok(result) = tokio::time::timeout(budget, async {
        while let Some(item) = stream.next().await {
            let value = item?;
            let plist = ios_core::deviceinfo::xpc_value_to_plist(&value);
            if json {
                crate::output::outln!("{}", serde_json::to_string(&plist_to_json(&plist))?);
            } else {
                if seen > 0 {
                    crate::output::outln!();
                }
                print_coredevice_value(&plist, false)?;
            }
            seen += 1;
            if let Some(limit) = limit {
                if seen >= limit {
                    break;
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    {
        result?;
    }
    Ok(())
}

fn resolve_developer_mode_status(
    all_values: Option<&plist::Dictionary>,
    amfi_value: Option<&plist::Value>,
) -> Option<bool> {
    all_values
        .and_then(|d| d.get(DEVELOPER_MODE_STATUS_KEY))
        .and_then(plist::Value::as_boolean)
        .or_else(|| amfi_value.and_then(plist_value_to_bool))
}

fn summarize_display_ioregistry(value: &plist::Value) -> serde_json::Value {
    let Some(dict) = value.as_dictionary() else {
        return serde_json::json!({
            "source": "diagnostics.ioregistry:IOMobileFramebuffer",
            "raw": plist_to_json(value),
        });
    };

    let mut obj = serde_json::Map::new();
    obj.insert(
        "source".to_string(),
        serde_json::Value::String("diagnostics.ioregistry:IOMobileFramebuffer".into()),
    );

    insert_string_field(&mut obj, "io_class", dict, "IOClass");
    insert_string_field(&mut obj, "io_name", dict, "IONameMatched");
    insert_string_field(&mut obj, "panel_id", dict, "Panel_ID");
    insert_bool_field(&mut obj, "external", dict, "external");
    insert_fixed_field(&mut obj, "ambient_brightness", dict, "AmbientBrightness");
    insert_fixed_field(&mut obj, "brightness_level", dict, "IOMFBBrightnessLevel");
    insert_fixed_field(
        &mut obj,
        "digital_dimming_level",
        dict,
        "IOMFBDigitalDimmingLevel",
    );

    if let Some(refresh) = dict.get("IOMFBDisplayRefresh") {
        obj.insert("display_refresh".to_string(), plist_to_json(refresh));
    }

    serde_json::Value::Object(obj)
}

fn summarize_coredevice_display_info(value: &plist::Value) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert(
        "source".to_string(),
        serde_json::Value::String("coredevice:getdisplayinfo".into()),
    );
    obj.insert("raw".to_string(), plist_to_json(value));
    serde_json::Value::Object(obj)
}

fn insert_string_field(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    output_key: &str,
    dict: &plist::Dictionary,
    plist_key: &str,
) {
    if let Some(value) = dict.get(plist_key).and_then(|v| v.as_string()) {
        obj.insert(
            output_key.to_string(),
            serde_json::Value::String(value.to_string()),
        );
    }
}

#[cfg(test)]
#[test]
fn plist_json_legacy_contract() {
    crate::plist_contract::check(
        plist_to_json(&crate::plist_contract::value()),
        serde_json::json!("007fff"),
        serde_json::json!(""),
        false,
    );
}

fn insert_bool_field(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    output_key: &str,
    dict: &plist::Dictionary,
    plist_key: &str,
) {
    if let Some(value) = dict.get(plist_key).and_then(|v| v.as_boolean()) {
        obj.insert(output_key.to_string(), serde_json::Value::Bool(value));
    }
}

fn insert_fixed_field(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    output_prefix: &str,
    dict: &plist::Dictionary,
    plist_key: &str,
) {
    if let Some(raw) = dict.get(plist_key).and_then(plist_integer_to_i64) {
        obj.insert(format!("{output_prefix}_raw"), serde_json::Value::from(raw));
        if let Some(num) = serde_json::Number::from_f64(raw as f64 / 65536.0) {
            obj.insert(output_prefix.to_string(), serde_json::Value::Number(num));
        }
    }
}

fn plist_integer_to_i64(value: &plist::Value) -> Option<i64> {
    match value {
        plist::Value::Integer(n) => n.as_signed().or_else(|| n.as_unsigned()?.try_into().ok()),
        _ => None,
    }
}

fn plist_value_to_bool(value: &plist::Value) -> Option<bool> {
    match value {
        plist::Value::Boolean(value) => Some(*value),
        plist::Value::Integer(value) => value
            .as_signed()
            .map(|value| value != 0)
            .or_else(|| value.as_unsigned().map(|value| value != 0)),
        plist::Value::String(value) => match value.to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn print_display_summary(summary: &serde_json::Value) -> Result<()> {
    let Some(obj) = summary.as_object() else {
        crate::output::outln!(
            "{}",
            serde_json::to_string_pretty(summary).unwrap_or_else(|_| "null".into())
        );
        return Ok(());
    };

    print_row(obj, "Source", "source")?;
    print_row(obj, "IOClass", "io_class")?;
    print_row(obj, "IONameMatched", "io_name")?;
    print_row(obj, "External", "external")?;
    print_row(obj, "Panel_ID", "panel_id")?;
    print_fixed_row(obj, "AmbientBrightness", "ambient_brightness")?;
    print_fixed_row(obj, "BrightnessLevel", "brightness_level")?;
    print_fixed_row(obj, "DigitalDimmingLevel", "digital_dimming_level")?;
    if let Some(value) = obj.get("display_refresh") {
        let rendered = serde_json::to_string(value).unwrap_or_else(|_| value.to_string());
        crate::output::outln!("DisplayRefresh:  {rendered}");
    }
    if let Some(value) = obj.get("raw") {
        let rendered = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
        crate::output::outln!("Raw:             {rendered}");
    }
    Ok(())
}

fn print_row(
    obj: &serde_json::Map<String, serde_json::Value>,
    label: &str,
    key: &str,
) -> Result<()> {
    if let Some(value) = obj.get(key) {
        crate::output::outln!("{label:<16} {}", format_json_value(value));
    }
    Ok(())
}

fn print_fixed_row(
    obj: &serde_json::Map<String, serde_json::Value>,
    label: &str,
    key: &str,
) -> Result<()> {
    let raw_key = format!("{key}_raw");
    match (obj.get(&raw_key), obj.get(key)) {
        (Some(raw), Some(value)) => {
            crate::output::outln!(
                "{label:<16} {} ({})",
                format_json_value(raw),
                format_json_value(value)
            );
        }
        (Some(raw), None) => crate::output::outln!("{label:<16} {}", format_json_value(raw)),
        _ => {}
    }
    Ok(())
}

fn print_value(value: &plist::Value) -> Result<()> {
    match value {
        plist::Value::String(s) => crate::output::outln!("{s}"),
        plist::Value::Boolean(v) => crate::output::outln!("{v}"),
        plist::Value::Integer(n) => {
            if let Some(i) = n.as_signed() {
                crate::output::outln!("{i}");
            } else if let Some(u) = n.as_unsigned() {
                crate::output::outln!("{u}");
            }
        }
        plist::Value::Real(v) => crate::output::outln!("{v}"),
        other => crate::output::outln!(
            "{}",
            serde_json::to_string_pretty(&plist_to_json(other)).unwrap_or_else(|_| "null".into())
        ),
    }
    Ok(())
}

fn print_coredevice_value(value: &plist::Value, json: bool) -> Result<()> {
    if json {
        crate::output::outln!("{}", serde_json::to_string_pretty(&plist_to_json(value))?);
    } else {
        for (key, rendered) in coredevice_detail_lines(value) {
            crate::output::outln!("{key}: {rendered}");
        }
    }
    Ok(())
}

fn coredevice_detail_lines(value: &plist::Value) -> Vec<(String, String)> {
    match value {
        plist::Value::Dictionary(dict) => {
            let mut lines: Vec<_> = dict
                .iter()
                .map(|(key, value)| (key.clone(), format_plist_value(value)))
                .collect();
            lines.sort_by(|a, b| a.0.cmp(&b.0));
            lines
        }
        other => vec![("Value".to_string(), format_plist_value(other))],
    }
}

fn format_plist_value(value: &plist::Value) -> String {
    match value {
        plist::Value::String(v) => v.clone(),
        plist::Value::Boolean(v) => v.to_string(),
        plist::Value::Integer(v) => {
            if let Some(i) = v.as_signed() {
                i.to_string()
            } else if let Some(u) = v.as_unsigned() {
                u.to_string()
            } else {
                "null".to_string()
            }
        }
        plist::Value::Real(v) => v.to_string(),
        other => serde_json::to_string(&plist_to_json(other)).unwrap_or_else(|_| "null".into()),
    }
}

fn format_json_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "null".to_string(),
        serde_json::Value::Bool(v) => v.to_string(),
        serde_json::Value::Number(v) => v.to_string(),
        serde_json::Value::String(v) => v.clone(),
        other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
    }
}

fn plist_to_json(v: &plist::Value) -> serde_json::Value {
    plist_json::to_json(
        v,
        PlistJsonPolicy::new(DataEncoding::HexString)
            .without_date_and_uid()
            .with_zero_integer_fallback(),
    )
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        command: InfoCmd,
    }

    #[test]
    fn parses_info_key_and_domain_flags() {
        let cmd = TestCli::parse_from([
            "info",
            "--domain",
            "com.apple.mobile.iTunes",
            "--key",
            "BuildVersion",
        ]);
        assert_eq!(
            cmd.command.domain.as_deref(),
            Some("com.apple.mobile.iTunes")
        );
        assert_eq!(cmd.command.key.as_deref(), Some("BuildVersion"));
    }

    #[test]
    fn parses_info_display_subcommand() {
        let cmd = TestCli::parse_from(["info", "display"]);
        assert!(matches!(cmd.command.sub, Some(InfoSub::Display(_))));
        assert_eq!(cmd.command.domain, None);
        assert_eq!(cmd.command.key, None);
    }

    #[test]
    fn parses_info_display_coredevice_mode() {
        let cmd = TestCli::parse_from(["info", "display", "--coredevice"]);
        match cmd.command.sub {
            Some(InfoSub::Display(args)) => assert!(args.coredevice),
            other => panic!("expected display subcommand, got {other:?}"),
        }
    }

    #[test]
    fn parses_info_lock_state_subcommand() {
        let cmd = TestCli::parse_from(["info", "lock-state"]);
        assert!(matches!(cmd.command.sub, Some(InfoSub::LockState)));
    }

    #[test]
    fn parses_info_device_info_subcommand() {
        let cmd = TestCli::parse_from(["info", "device-info"]);
        assert!(matches!(cmd.command.sub, Some(InfoSub::DeviceInfo)));
    }

    #[test]
    fn parses_info_auth_standby_motion_and_display_stream_subcommands() {
        let auth = TestCli::parse_from(["info", "auth-identifiers"]);
        assert!(matches!(auth.command.sub, Some(InfoSub::AuthIdentifiers)));

        let display_stream = TestCli::parse_from([
            "info",
            "display",
            "--stream",
            "--count",
            "2",
            "--timeout-secs",
            "15",
        ]);
        match display_stream.command.sub {
            Some(InfoSub::Display(args)) => {
                assert!(args.stream);
                assert_eq!(args.count, Some(2));
                assert_eq!(args.timeout_secs, Some(15));
            }
            other => panic!("expected display stream subcommand, got {other:?}"),
        }

        let standby =
            TestCli::parse_from(["info", "standby", "--count", "3", "--timeout-secs", "12"]);
        match standby.command.sub {
            Some(InfoSub::Standby(args)) => {
                assert_eq!(args.count, Some(3));
                assert_eq!(args.timeout_secs, Some(12));
            }
            other => panic!("expected standby subcommand, got {other:?}"),
        }

        let capabilities = TestCli::parse_from(["info", "motion", "capabilities"]);
        assert!(matches!(
            capabilities.command.sub,
            Some(InfoSub::Motion(InfoMotionArgs {
                sub: InfoMotionSub::Capabilities
            }))
        ));

        let state = TestCli::parse_from(["info", "motion", "state", "--timeout-secs", "5"]);
        match state.command.sub {
            Some(InfoSub::Motion(InfoMotionArgs {
                sub: InfoMotionSub::State(args),
            })) => {
                assert_eq!(args.count, None);
                assert_eq!(args.timeout_secs, Some(5));
            }
            other => panic!("expected motion state subcommand, got {other:?}"),
        }

        let hinge = TestCli::parse_from([
            "info",
            "motion",
            "hinge",
            "--threshold-deg",
            "0.5",
            "--interval-secs",
            "0.05",
            "--count",
            "4",
        ]);
        match hinge.command.sub {
            Some(InfoSub::Motion(InfoMotionArgs {
                sub: InfoMotionSub::Hinge(args),
            })) => {
                assert_eq!(args.threshold_deg, 0.5);
                assert_eq!(args.interval_secs, 0.05);
                assert_eq!(args.count, Some(4));
            }
            other => panic!("expected motion hinge subcommand, got {other:?}"),
        }

        let spatial = TestCli::parse_from(["info", "motion", "spatial", "--count", "1"]);
        assert!(matches!(
            spatial.command.sub,
            Some(InfoSub::Motion(InfoMotionArgs {
                sub: InfoMotionSub::Spatial(_)
            }))
        ));
    }

    #[test]
    fn resolve_stream_bounds_and_motion_validation_enforce_limits() {
        assert_eq!(
            resolve_stream_bounds(None, None).unwrap(),
            (
                Some(1),
                std::time::Duration::from_secs(DEFAULT_STREAM_TIMEOUT_SECS)
            )
        );
        assert_eq!(
            resolve_stream_bounds(Some(5), None).unwrap(),
            (
                Some(5),
                std::time::Duration::from_secs(DEFAULT_STREAM_TIMEOUT_SECS)
            )
        );
        assert_eq!(
            resolve_stream_bounds(None, Some(7)).unwrap(),
            (None, std::time::Duration::from_secs(7))
        );
        assert!(resolve_stream_bounds(None, Some(0)).is_err());

        assert!(validate_motion_stream_args(1.0, 0.1).is_ok());
        assert!(validate_motion_stream_args(0.0, 0.05).is_ok());
        assert!(validate_motion_stream_args(-1.0, 0.1).is_err());
        assert!(validate_motion_stream_args(1.0, 0.0).is_err());
        assert!(validate_motion_stream_args(f64::NAN, 0.1).is_err());
    }

    #[test]
    fn parses_info_lockdown_subcommand() {
        let cmd = TestCli::parse_from(["info", "lockdown"]);
        assert!(matches!(cmd.command.sub, Some(InfoSub::Lockdown(_))));
        assert_eq!(cmd.command.domain, None);
        assert_eq!(cmd.command.key, None);
    }

    #[test]
    fn parses_info_lockdown_key_flag() {
        let cmd = TestCli::parse_from(["info", "lockdown", "--key", "ProductVersion"]);
        match cmd.command.sub {
            Some(InfoSub::Lockdown(args)) => {
                assert_eq!(args.key.as_deref(), Some("ProductVersion"));
                assert_eq!(args.domain, None);
            }
            other => panic!("expected lockdown subcommand, got {other:?}"),
        }
    }

    #[test]
    fn summarizes_iomobileframebuffer_display_fields() {
        let value = plist::Value::Dictionary(plist::Dictionary::from_iter([
            (
                "IOClass".to_string(),
                plist::Value::String("AppleCLCD2".into()),
            ),
            (
                "IONameMatched".to_string(),
                plist::Value::String("dispext0,t8150".into()),
            ),
            ("external".to_string(), plist::Value::Boolean(true)),
            (
                "AmbientBrightness".to_string(),
                plist::Value::Integer(65536.into()),
            ),
            (
                "IOMFBBrightnessLevel".to_string(),
                plist::Value::Integer(131072.into()),
            ),
            (
                "IOMFBDigitalDimmingLevel".to_string(),
                plist::Value::Integer(327680.into()),
            ),
            (
                "Panel_ID".to_string(),
                plist::Value::String("panel-123".into()),
            ),
        ]));

        let summary = summarize_display_ioregistry(&value);
        let obj = summary.as_object().unwrap();
        assert_eq!(obj["source"], "diagnostics.ioregistry:IOMobileFramebuffer");
        assert_eq!(obj["io_class"], "AppleCLCD2");
        assert_eq!(obj["io_name"], "dispext0,t8150");
        assert_eq!(obj["external"], true);
        assert_eq!(obj["panel_id"], "panel-123");
        assert_eq!(obj["ambient_brightness_raw"], 65536);
        assert_eq!(obj["brightness_level_raw"], 131072);
        assert_eq!(obj["digital_dimming_level_raw"], 327680);
        assert_eq!(obj["ambient_brightness"], 1.0);
        assert_eq!(obj["brightness_level"], 2.0);
        assert_eq!(obj["digital_dimming_level"], 5.0);
    }

    #[test]
    fn developer_mode_status_falls_back_to_amfi_domain_value() {
        let amfi_value = plist::Value::Boolean(true);
        let resolved = resolve_developer_mode_status(None, Some(&amfi_value));
        assert_eq!(resolved, Some(true));
    }

    #[test]
    fn developer_mode_status_prefers_global_value_when_present() {
        let all_values = plist::Dictionary::from_iter([(
            DEVELOPER_MODE_STATUS_KEY.to_string(),
            plist::Value::Boolean(false),
        )]);
        let amfi_value = plist::Value::Boolean(true);
        let resolved = resolve_developer_mode_status(Some(&all_values), Some(&amfi_value));
        assert_eq!(resolved, Some(false));
    }

    #[test]
    fn coredevice_detail_lines_render_sorted_dictionary_values() {
        let value = plist::Value::Dictionary(plist::Dictionary::from_iter([
            (
                "LockState".to_string(),
                plist::Value::String("Unlocked".into()),
            ),
            ("PasscodeSet".to_string(), plist::Value::Boolean(true)),
        ]));

        assert_eq!(
            coredevice_detail_lines(&value),
            vec![
                ("LockState".to_string(), "Unlocked".to_string()),
                ("PasscodeSet".to_string(), "true".to_string()),
            ]
        );
    }
}
