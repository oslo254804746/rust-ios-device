use std::collections::HashSet;
use std::time::Duration;

use anyhow::Result;
use ios_core::accessibility_audit::{
    AccessibilityAuditClient, FocusElement, MoveDirection, RSD_SERVICE_NAME, SERVICE_NAME,
};
use ios_core::device::{ConnectOptions, ConnectedDevice, ServiceStream};
use ios_core::TunMode;

const MAX_CONSECUTIVE_FOCUS_TIMEOUTS: usize = 5;

#[derive(clap::Args)]
pub struct AccessibilityAuditCmd {
    #[command(subcommand)]
    sub: AccessibilityAuditSub,
}

#[derive(clap::Subcommand)]
enum AccessibilityAuditSub {
    /// Display accessibility audit capabilities
    Capabilities,
    /// List supported accessibility audit types
    AuditTypes,
    /// Dump current accessibility settings
    Settings,
    /// Run one or more accessibility audit types
    RunAudit {
        #[arg(required = true)]
        types: Vec<String>,
    },
    /// Traverse focusable UI elements and print each unique item once
    ListItems {
        #[arg(
            long,
            default_value = "50",
            help = "Maximum number of unique items to collect"
        )]
        limit: usize,
        #[arg(
            long,
            default_value = "1",
            help = "Per-item timeout in seconds while waiting for focus change events"
        )]
        timeout: u64,
    },
    /// Navigate focus in a direction and describe the element
    Navigate {
        /// Direction: next, prev, first, last
        direction: String,
        #[arg(
            long,
            default_value = "2",
            help = "Timeout in seconds for focus change"
        )]
        timeout: u64,
    },
    /// Tap (activate) the currently focused element
    Tap {
        #[arg(
            long,
            default_value = "2",
            help = "Timeout in seconds for initial focus"
        )]
        timeout: u64,
    },
    /// Describe the currently focused element
    Describe {
        #[arg(long, default_value = "2", help = "Timeout in seconds for focus")]
        timeout: u64,
    },
}

impl AccessibilityAuditCmd {
    pub async fn run(self, udid: Option<String>, json: bool) -> Result<()> {
        let udid =
            udid.ok_or_else(|| anyhow::anyhow!("--udid required for accessibility-audit"))?;

        match self.sub {
            AccessibilityAuditSub::Capabilities => run_capabilities(&udid, json).await,
            AccessibilityAuditSub::AuditTypes => run_audit_types(&udid, json).await,
            AccessibilityAuditSub::Settings => run_settings(&udid, json).await,
            AccessibilityAuditSub::RunAudit { types } => run_audit(&udid, &types, json).await,
            AccessibilityAuditSub::ListItems { limit, timeout } => {
                run_list_items(&udid, limit, timeout, json).await
            }
            AccessibilityAuditSub::Navigate { direction, timeout } => {
                run_navigate(&udid, &direction, timeout, json).await
            }
            AccessibilityAuditSub::Tap { timeout } => run_tap(&udid, timeout, json).await,
            AccessibilityAuditSub::Describe { timeout } => run_describe(&udid, timeout, json).await,
        }
    }
}

async fn run_capabilities(udid: &str, json: bool) -> Result<()> {
    let (_device, stream, version, use_rsd) = connect_accessibility_audit(udid).await?;
    let mut client = if use_rsd {
        AccessibilityAuditClient::new_rsd(stream, version)
    } else {
        AccessibilityAuditClient::new(stream, version)
    };
    let capabilities = client.capabilities().await?;
    if json {
        crate::output::outln!("{}", serde_json::to_string_pretty(&capabilities)?);
    } else {
        for capability in capabilities {
            crate::output::outln!("{capability}");
        }
    }
    Ok(())
}

async fn run_audit_types(udid: &str, json: bool) -> Result<()> {
    let (_device, stream, version, use_rsd) = connect_accessibility_audit(udid).await?;
    let mut client = if use_rsd {
        AccessibilityAuditClient::new_rsd(stream, version)
    } else {
        AccessibilityAuditClient::new(stream, version)
    };
    let types = client.supported_audit_types().await?;
    crate::output::outln!("{}", render_json_value(&types, json)?);
    Ok(())
}

async fn run_settings(udid: &str, json: bool) -> Result<()> {
    let (_device, stream, version, use_rsd) = connect_accessibility_audit(udid).await?;
    let mut client = if use_rsd {
        AccessibilityAuditClient::new_rsd(stream, version)
    } else {
        AccessibilityAuditClient::new(stream, version)
    };
    let settings = client.settings().await?;
    crate::output::outln!("{}", render_json_value(&settings, json)?);
    Ok(())
}

async fn run_audit(udid: &str, types: &[String], json: bool) -> Result<()> {
    let (_device, stream, version, use_rsd) = connect_accessibility_audit(udid).await?;
    let mut client = if use_rsd {
        AccessibilityAuditClient::new_rsd(stream, version)
    } else {
        AccessibilityAuditClient::new(stream, version)
    };
    let result = client.run_audit(types).await?;
    crate::output::outln!("{}", render_json_value(&result, json)?);
    Ok(())
}

async fn run_list_items(udid: &str, limit: usize, timeout: u64, json: bool) -> Result<()> {
    let (device, stream, version, use_rsd) = connect_accessibility_audit(udid).await?;
    let mut client = if use_rsd {
        AccessibilityAuditClient::new_rsd(stream, version)
    } else {
        AccessibilityAuditClient::new(stream, version)
    };
    let result = inspection_or_cancel(async {
        let timeout = Duration::from_secs(timeout.max(1));
        let mut traversal = FocusTraversal::default();
        prepare_focus_inspector(&mut client, timeout, &mut traversal, limit).await?;

        if limit > 0 {
            client.move_focus(MoveDirection::Next).await?;
        }

        while traversal.should_continue(limit) {
            match client.next_focus_change_with_idle_timeout(timeout).await? {
                Some(focus) => {
                    if !traversal.record_focus(focus) {
                        break;
                    }
                    if traversal.should_continue(limit) {
                        client.move_focus(MoveDirection::Next).await?;
                    }
                }
                None => {
                    if !traversal.continue_after_timeout()? {
                        break;
                    }
                    client.move_focus(MoveDirection::Next).await?;
                }
            }
        }
        let items = traversal.into_items();

        if json {
            crate::output::outln!("{}", serde_json::to_string_pretty(&items)?);
        } else {
            for (index, item) in items.iter().enumerate() {
                print_focus(index + 1, item)?;
            }
        }

        Ok(())
    })
    .await;
    let result = match result {
        Err(error) if is_empty_focus_timeout(&error) => {
            let locked = probe_device_locked(&device, use_rsd).await;
            let hint = focus_timeout_hint(locked);
            let _ = crate::output::write_error_line(format_args!("Hint: {hint}"));
            Err(error.context(hint))
        }
        other => other,
    };
    finish_inspection(&mut client, result).await
}

fn is_empty_focus_timeout(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
}

fn focus_timeout_hint(locked: Option<bool>) -> &'static str {
    match locked {
        Some(true) => {
            "device screen appears to be locked; unlock the device, open a foreground app, and retry accessibility-audit list-items"
        }
        Some(false) => {
            "timed out waiting for accessibility focus change; ensure a foreground app is open and VoiceOver/accessibility focus is available"
        }
        None => {
            "timed out waiting for accessibility focus change; the device screen may be locked or VoiceOver/focus unavailable — unlock the device, open a foreground app, and retry"
        }
    }
}

fn parse_lockstate_is_locked(value: &ios_core::XpcValue) -> Option<bool> {
    let dict = value.as_dict()?;
    if let Some(ios_core::XpcValue::Bool(locked)) =
        dict.get("isLocked").or_else(|| dict.get("locked"))
    {
        return Some(*locked);
    }
    if let Some(ios_core::XpcValue::Bool(required)) = dict.get("passcodeRequired") {
        return Some(*required);
    }
    if let Some(ios_core::XpcValue::String(state)) =
        dict.get("LockState").or_else(|| dict.get("lockState"))
    {
        if state.eq_ignore_ascii_case("locked") {
            return Some(true);
        }
        if state.eq_ignore_ascii_case("unlocked") {
            return Some(false);
        }
    }
    None
}

async fn probe_device_locked(device: &ConnectedDevice, use_rsd: bool) -> Option<bool> {
    let probe = async {
        if use_rsd {
            if let Ok(xpc) = device
                .connect_xpc_service(ios_core::deviceinfo::SERVICE_NAME)
                .await
            {
                let mut info =
                    ios_core::deviceinfo::DeviceInfoClient::new(xpc, device.info.udid.clone());
                if let Ok(state) = info.get_lockstate().await {
                    if let Some(locked) = parse_lockstate_is_locked(&state) {
                        return Some(locked);
                    }
                }
            }
        }
        match device.lockdown_get_value(Some("PasswordProtected")).await {
            Ok(value) => value.as_boolean(),
            Err(ios_core::CoreError::Lockdown(err))
                if err.to_string().contains("PasswordProtected") =>
            {
                Some(true)
            }
            Err(_) => None,
        }
    };
    tokio::time::timeout(Duration::from_secs(3), probe)
        .await
        .ok()
        .flatten()
}

async fn prepare_focus_inspector(
    client: &mut AccessibilityAuditClient<ServiceStream>,
    timeout: Duration,
    traversal: &mut FocusTraversal,
    limit: usize,
) -> Result<()> {
    client.set_app_monitoring_enabled(true).await?;

    // Match go-ios TurnOff -> SwitchToDevice -> EnableSelectionMode ordering.
    client.set_monitored_event_type(0).await?;
    let _ = tokio::time::timeout(timeout, client.wait_for_monitored_event_type_changed()).await;
    client.focus_on_element().await?;
    let _ = client.next_focus_change_with_idle_timeout(timeout).await?;
    client.preview_on_element().await?;
    client.highlight_issue().await?;
    client.set_show_visuals(false).await?;

    let _ = client.settings().await?;
    client.set_show_ignored_elements(false).await?;
    client.set_audit_target_pid(0).await?;
    client.focus_on_element().await?;
    if let Some(focus) = client.next_focus_change_with_idle_timeout(timeout).await? {
        if limit > 0 {
            let _ = traversal.record_focus(focus);
        }
    }
    client.preview_on_element().await?;
    client.highlight_issue().await?;

    client.set_monitored_event_type(2).await?;
    client.set_show_visuals(true).await?;
    let _ = tokio::time::timeout(timeout, client.wait_for_monitored_event_type_changed()).await;
    Ok(())
}

#[derive(Default)]
struct FocusTraversal {
    items: Vec<FocusElement>,
    seen: HashSet<String>,
    consecutive_timeouts: usize,
}

impl FocusTraversal {
    fn should_continue(&self, limit: usize) -> bool {
        self.items.len() < limit
    }

    fn record_focus(&mut self, focus: FocusElement) -> bool {
        self.consecutive_timeouts = 0;
        if !self.seen.insert(focus.platform_identifier.clone()) {
            return false;
        }
        self.items.push(focus);
        true
    }

    fn record_timeout(&mut self) -> bool {
        self.consecutive_timeouts += 1;
        self.consecutive_timeouts < MAX_CONSECUTIVE_FOCUS_TIMEOUTS
    }

    fn continue_after_timeout(&mut self) -> Result<bool> {
        if self.record_timeout() {
            Ok(true)
        } else if self.is_empty() {
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out waiting for focus change",
            )
            .into())
        } else {
            Ok(false)
        }
    }

    fn into_items(self) -> Vec<FocusElement> {
        self.items
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

fn parse_direction(s: &str) -> Result<MoveDirection> {
    match s.to_ascii_lowercase().as_str() {
        "next" | "n" => Ok(MoveDirection::Next),
        "prev" | "previous" | "p" => Ok(MoveDirection::Previous),
        "first" | "f" => Ok(MoveDirection::First),
        "last" | "l" => Ok(MoveDirection::Last),
        _ => Err(anyhow::anyhow!(
            "unknown direction '{s}': use next, prev, first, or last"
        )),
    }
}

async fn run_navigate(udid: &str, direction: &str, timeout: u64, json: bool) -> Result<()> {
    let direction = parse_direction(direction)?;
    let (_device, stream, version, use_rsd) = connect_accessibility_audit(udid).await?;
    let mut client = if use_rsd {
        AccessibilityAuditClient::new_rsd(stream, version)
    } else {
        AccessibilityAuditClient::new(stream, version)
    };

    let result = inspection_or_cancel(async {
        let timeout = Duration::from_secs(timeout.max(1));
        client.set_app_monitoring_enabled(true).await?;
        client.set_monitored_event_type(2).await?;
        client.set_show_visuals(true).await?;

        match client.navigate(direction, timeout).await? {
            Some(focus) => {
                if json {
                    crate::output::outln!("{}", serde_json::to_string_pretty(&focus)?);
                } else {
                    print_focus(1, &focus)?;
                }
            }
            None => {
                crate::output::write_error_line(format_args!(
                    "No focus change received within timeout"
                ))?;
            }
        }
        Ok(())
    })
    .await;
    finish_inspection(&mut client, result).await
}

async fn acquire_focused_element<S>(
    client: &mut AccessibilityAuditClient<S>,
    timeout: Duration,
) -> Result<Option<FocusElement>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    let step_timeout = (timeout / 3)
        .clamp(Duration::from_millis(500), Duration::from_millis(1200))
        .min(timeout);

    client.move_focus(MoveDirection::First).await?;
    if let Some(focus) = client
        .next_focus_change_with_idle_timeout(step_timeout)
        .await?
    {
        return Ok(Some(focus));
    }

    // When focus was already on the First element, MoveDirection::First is a no-op
    // and axAuditDaemon does not emit hostInspectorCurrentElementChanged:. Nudge
    // focus to a neighboring element and back to First so the event fires.
    for nudge in [MoveDirection::Next, MoveDirection::Last] {
        client.move_focus(nudge).await?;
        if let Some(nudged) = client
            .next_focus_change_with_idle_timeout(step_timeout)
            .await?
        {
            client.move_focus(MoveDirection::First).await?;
            if let Some(first) = client
                .next_focus_change_with_idle_timeout(step_timeout)
                .await?
            {
                return Ok(Some(first));
            }
            return Ok(Some(nudged));
        }
    }

    client.focus_on_element().await?;
    Ok(client
        .next_focus_change_with_idle_timeout(step_timeout)
        .await?)
}

async fn run_tap(udid: &str, timeout: u64, json: bool) -> Result<()> {
    let (_device, stream, version, use_rsd) = connect_accessibility_audit(udid).await?;
    let mut client = if use_rsd {
        AccessibilityAuditClient::new_rsd(stream, version)
    } else {
        AccessibilityAuditClient::new(stream, version)
    };

    let result = inspection_or_cancel(async {
        let timeout = Duration::from_secs(timeout.max(1));
        client.set_app_monitoring_enabled(true).await?;
        client.set_monitored_event_type(2).await?;
        client.set_show_visuals(true).await?;

        // Get current element first
        let focus = acquire_focused_element(&mut client, timeout).await?;
        match focus {
            Some(focus) => {
                let element_bytes = decode_focus_identifier(&focus.platform_identifier)?;
                client.perform_action_activate(&element_bytes).await?;
                if json {
                    crate::output::outln!(
                        "{}",
                        serde_json::json!({"action": "activate", "element": focus})
                    );
                } else {
                    crate::output::outln!(
                        "Activated: {}",
                        focus.caption.as_deref().unwrap_or("<no caption>")
                    );
                }
            }
            None => {
                return Err(anyhow::anyhow!("no focused element to tap"));
            }
        }
        Ok(())
    })
    .await;
    finish_inspection(&mut client, result).await
}

async fn run_describe(udid: &str, timeout: u64, json: bool) -> Result<()> {
    let (_device, stream, version, use_rsd) = connect_accessibility_audit(udid).await?;
    let mut client = if use_rsd {
        AccessibilityAuditClient::new_rsd(stream, version)
    } else {
        AccessibilityAuditClient::new(stream, version)
    };

    let result = inspection_or_cancel(async {
        let timeout = Duration::from_secs(timeout.max(1));
        client.set_app_monitoring_enabled(true).await?;
        client.set_monitored_event_type(2).await?;
        client.set_show_visuals(true).await?;

        let focus = acquire_focused_element(&mut client, timeout).await?;
        match focus {
            Some(focus) => {
                if json {
                    crate::output::outln!("{}", serde_json::to_string_pretty(&focus)?);
                } else {
                    print_focus(1, &focus)?;
                    if let Some(ref desc) = focus.spoken_description {
                        crate::output::outln!("  voice: {desc}");
                    }
                }
            }
            None => {
                crate::output::write_error_line(format_args!(
                    "No focused element found within timeout"
                ))?;
            }
        }
        Ok(())
    })
    .await;
    finish_inspection(&mut client, result).await
}

fn decode_focus_identifier(value: &str) -> Result<Vec<u8>> {
    hex::decode(value)
        .map_err(|error| crate::output::received_error("invalid platform identifier", error))
}

async fn inspection_or_cancel(
    operation: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    tokio::select! {
        result = operation => result,
        signal = tokio::signal::ctrl_c() => {
            signal?;
            Err(anyhow::Error::new(ios_core::OperationCancelled::new()).context("accessibility inspection cancelled"))
        }
    }
}

async fn finish_inspection(
    client: &mut AccessibilityAuditClient<ServiceStream>,
    result: Result<()>,
) -> Result<()> {
    let cleanup = tokio::time::timeout(Duration::from_secs(3), client.disable_inspector())
        .await
        .map_err(|error| {
            anyhow::Error::new(error).context("accessibility inspector cleanup timed out")
        })
        .and_then(|result| result.map_err(Into::into));
    match result {
        Ok(()) => cleanup,
        Err(error) => {
            if cleanup.is_err() {
                let _ = crate::output::write_error_line(format_args!(
                    "Accessibility inspector cleanup also failed"
                ));
            }
            Err(error)
        }
    }
}

async fn connect_accessibility_audit(
    udid: &str,
) -> Result<(ConnectedDevice, ServiceStream, u64, bool)> {
    let probe = ios_core::connect(
        udid,
        ConnectOptions {
            tun_mode: TunMode::Userspace,
            pair_record_path: None,
            skip_tunnel: true,
        },
    )
    .await?;
    let version = probe.product_version().await?;
    let product_major = version.major as u64;
    drop(probe);

    if version.major >= 17 {
        let device = ios_core::connect(
            udid,
            ConnectOptions {
                tun_mode: TunMode::Userspace,
                pair_record_path: None,
                skip_tunnel: false,
            },
        )
        .await?;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let stream = device.connect_rsd_service(RSD_SERVICE_NAME).await?;
        Ok((device, stream, product_major, true))
    } else {
        let device = ios_core::connect(
            udid,
            ConnectOptions {
                tun_mode: TunMode::Userspace,
                pair_record_path: None,
                skip_tunnel: true,
            },
        )
        .await?;
        let stream = device.connect_service(SERVICE_NAME).await?;
        Ok((device, stream, product_major, false))
    }
}

fn render_json_value(value: &serde_json::Value, json: bool) -> Result<String> {
    if json {
        Ok(serde_json::to_string_pretty(value)?)
    } else if let Some(array) = value.as_array() {
        Ok(array
            .iter()
            .map(|item| {
                item.as_str()
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| serde_json::to_string_pretty(item).unwrap_or_default())
            })
            .collect::<Vec<_>>()
            .join("\n"))
    } else {
        Ok(serde_json::to_string_pretty(value)?)
    }
}

fn print_focus(index: usize, focus: &FocusElement) -> Result<()> {
    crate::output::outln!(
        "[{index}] {}",
        focus.caption.as_deref().unwrap_or("<no caption>")
    );
    if let Some(spoken_description) = &focus.spoken_description {
        crate::output::outln!("  spoken: {spoken_description}");
    }
    crate::output::outln!("  platform_identifier: {}", focus.platform_identifier);
    crate::output::outln!("  estimated_uid: {}", focus.estimated_uid);
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn owner_guards_empty_focus_timeout_retains_partial_traversal_policy() {
        let mut empty = super::FocusTraversal::default();
        for _ in 1..super::MAX_CONSECUTIVE_FOCUS_TIMEOUTS {
            assert!(empty.continue_after_timeout().unwrap());
        }
        let error = empty.continue_after_timeout().unwrap_err();
        assert_eq!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::Timeout
        );
        let io = error.downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(io.kind(), std::io::ErrorKind::TimedOut);
        assert!(io.raw_os_error().is_none());
        assert!(io.get_ref().unwrap().source().is_none());
        assert!(!error
            .chain()
            .any(|source| source.is::<tokio::time::error::Elapsed>()));
        let message = crate::output::operation_failure_message(
            crate::output::ErrorFormat::Json,
            "accessibility-audit",
            &error,
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&message).unwrap();
        assert_eq!(value["error"]["class"], "timeout");
        assert_eq!(value["error"]["effects"], "unknown");

        let mut partial = super::FocusTraversal::default();
        assert!(partial.record_focus(test_focus("owned-focus")));
        for _ in 1..super::MAX_CONSECUTIVE_FOCUS_TIMEOUTS {
            assert!(partial.continue_after_timeout().unwrap());
        }
        assert!(!partial.continue_after_timeout().unwrap());
        assert_eq!(partial.into_items().len(), 1);

        let mut reset = super::FocusTraversal::default();
        for _ in 1..super::MAX_CONSECUTIVE_FOCUS_TIMEOUTS {
            assert!(reset.continue_after_timeout().unwrap());
        }
        assert!(reset.record_focus(test_focus("owned-focus")));
        for _ in 1..super::MAX_CONSECUTIVE_FOCUS_TIMEOUTS {
            assert!(reset.continue_after_timeout().unwrap());
        }
        assert!(!reset.continue_after_timeout().unwrap());
    }

    #[test]
    fn cli_native_sources_focus_identifier_is_received_data() {
        let error = super::decode_focus_identifier("owned-private-identifier").unwrap_err();
        assert_eq!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::Protocol
        );
        assert!(error.chain().any(|source| source.is::<hex::FromHexError>()));
        assert_eq!(
            super::decode_focus_identifier("0001ff").unwrap(),
            [0, 1, 255]
        );
        let json = crate::output::operation_failure_message(
            crate::output::ErrorFormat::Json,
            "accessibility-audit",
            &error,
        )
        .unwrap();
        assert!(!json.contains("owned-private"));
    }
    use clap::Parser;

    use super::{parse_direction, AccessibilityAuditSub, FocusElement, FocusTraversal};
    use ios_core::accessibility_audit::MoveDirection;

    #[tokio::test]
    async fn failed_inspection_still_disables_monitoring_and_preserves_original_error() {
        use ios_core::dtx::{read_dtx_frame, DtxPayload, NSObject};
        let (stream, mut peer) = tokio::io::duplex(8192);
        let stream: ios_core::device::ServiceStream = Box::new(stream);
        let task = tokio::spawn(async move {
            let mut client =
                ios_core::accessibility_audit::AccessibilityAuditClient::new(stream, 17);
            super::finish_inspection(
                &mut client,
                Err(anyhow::anyhow!("inspection fixture error")),
            )
            .await
            .unwrap_err()
        });
        for _ in 0..6 {
            let message = read_dtx_frame(&mut peer).await.unwrap();
            if let DtxPayload::MethodInvocation { selector, args } = message.payload {
                if selector == "deviceSetAppMonitoringEnabled:" {
                    assert_eq!(args, vec![NSObject::Bool(false)]);
                    assert_eq!(task.await.unwrap().to_string(), "inspection fixture error");
                    return;
                }
            }
        }
        panic!("cleanup never disabled app monitoring");
    }

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        command: AccessibilityAuditSub,
    }

    #[test]
    fn parses_capabilities_subcommand() {
        let parsed = TestCli::try_parse_from(["accessibility-audit", "capabilities"]);
        assert!(parsed.is_ok(), "capabilities command should parse");
    }

    #[test]
    fn parses_list_items_subcommand() {
        let parsed = TestCli::try_parse_from([
            "accessibility-audit",
            "list-items",
            "--limit",
            "10",
            "--timeout",
            "2",
        ]);
        assert!(parsed.is_ok(), "list-items command should parse");
    }

    #[test]
    fn parses_navigate_subcommand() {
        let parsed =
            TestCli::try_parse_from(["accessibility-audit", "navigate", "next", "--timeout", "3"]);
        assert!(parsed.is_ok(), "navigate command should parse");
    }

    #[test]
    fn parses_tap_subcommand() {
        let parsed = TestCli::try_parse_from(["accessibility-audit", "tap"]);
        assert!(parsed.is_ok(), "tap command should parse");
    }

    #[test]
    fn parses_describe_subcommand() {
        let parsed = TestCli::try_parse_from(["accessibility-audit", "describe", "--timeout", "5"]);
        assert!(parsed.is_ok(), "describe command should parse");
    }

    #[test]
    fn parse_direction_accepts_valid_values() {
        assert_eq!(parse_direction("next").unwrap(), MoveDirection::Next);
        assert_eq!(parse_direction("n").unwrap(), MoveDirection::Next);
        assert_eq!(parse_direction("prev").unwrap(), MoveDirection::Previous);
        assert_eq!(
            parse_direction("previous").unwrap(),
            MoveDirection::Previous
        );
        assert_eq!(parse_direction("first").unwrap(), MoveDirection::First);
        assert_eq!(parse_direction("last").unwrap(), MoveDirection::Last);
        assert!(parse_direction("invalid").is_err());
    }

    #[test]
    fn list_items_tolerates_transient_timeouts_and_resets_after_focus() {
        let mut traversal = FocusTraversal::default();

        for _ in 0..(super::MAX_CONSECUTIVE_FOCUS_TIMEOUTS - 1) {
            assert!(
                traversal.record_timeout(),
                "transient timeout should keep traversal alive"
            );
        }

        assert!(traversal.record_focus(test_focus("A")));

        for _ in 0..(super::MAX_CONSECUTIVE_FOCUS_TIMEOUTS - 1) {
            assert!(
                traversal.record_timeout(),
                "focus event should reset timeout counter"
            );
        }

        assert!(
            !traversal.record_timeout(),
            "fifth consecutive timeout should stop traversal"
        );
    }

    #[test]
    fn list_items_stops_on_duplicate_focus_identifier() {
        let mut traversal = FocusTraversal::default();

        assert!(traversal.record_focus(test_focus("A")));
        assert!(traversal.record_focus(test_focus("B")));
        assert!(
            !traversal.record_focus(test_focus("B")),
            "duplicate focus identifier should stop traversal"
        );

        let items = traversal.into_items();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].platform_identifier, "A");
        assert_eq!(items[1].platform_identifier, "B");
    }

    fn test_focus(platform_identifier: &str) -> FocusElement {
        FocusElement {
            platform_identifier: platform_identifier.to_owned(),
            estimated_uid: format!("uid-{platform_identifier}"),
            caption: Some(format!("caption-{platform_identifier}")),
            spoken_description: None,
        }
    }

    #[test]
    fn focus_timeout_hints_and_lockstate_parsing_report_locked_precondition() {
        use indexmap::IndexMap;
        use ios_core::XpcValue;

        let locked_hint = super::focus_timeout_hint(Some(true));
        assert!(locked_hint.contains("locked"));
        assert!(locked_hint.contains("unlock"));

        let unlocked_hint = super::focus_timeout_hint(Some(false));
        assert!(unlocked_hint.contains("VoiceOver"));

        let unknown_hint = super::focus_timeout_hint(None);
        assert!(unknown_hint.contains("locked"));
        assert!(unknown_hint.contains("VoiceOver"));

        let passcode = XpcValue::Dictionary(IndexMap::from([(
            "passcodeRequired".to_string(),
            XpcValue::Bool(true),
        )]));
        assert_eq!(super::parse_lockstate_is_locked(&passcode), Some(true));

        let is_locked = XpcValue::Dictionary(IndexMap::from([(
            "isLocked".to_string(),
            XpcValue::Bool(false),
        )]));
        assert_eq!(super::parse_lockstate_is_locked(&is_locked), Some(false));

        let string_locked = XpcValue::Dictionary(IndexMap::from([(
            "LockState".to_string(),
            XpcValue::String("Locked".to_string()),
        )]));
        assert_eq!(super::parse_lockstate_is_locked(&string_locked), Some(true));

        let empty = XpcValue::Dictionary(IndexMap::new());
        assert_eq!(super::parse_lockstate_is_locked(&empty), None);

        let timeout_err: anyhow::Error =
            std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out").into();
        assert!(super::is_empty_focus_timeout(&timeout_err));
        let with_hint = timeout_err.context(locked_hint);
        assert_eq!(
            ios_core::classify_error(with_hint.as_ref()),
            ios_core::ErrorClass::Timeout
        );
        let other_err: anyhow::Error =
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied").into();
        assert!(!super::is_empty_focus_timeout(&other_err));
    }
}
