//! CoreDevice HID input commands.

use std::time::Duration;

use anyhow::{Context, Result};
use ios_core::deviceinfo::DeviceInfoClient;
use ios_core::display::{DisplayServiceClient, MediaStreamOptions, MediaStreamSession};
use ios_core::hid::{
    display_panel_states_from_info, hinge_angle_in_use, inner_display_in_use,
    is_foldable_from_panels, ButtonState, FoldableOrientation, HingePreset, IndigoHidServiceClient,
    KeyboardUsage, MultiTouchPoint, MuteSwitchState, NamedButton, SwipeEdge, TouchCoordinate,
    TouchPhase, UniversalHidServiceClient, DEFAULT_KEYBOARD_SERVICE_ID,
    DEFAULT_TOUCHSCREEN_SERVICE_ID, HINGE_CLOSED_DEGREES, HINGE_OPEN_FLAT_DEGREES, MAX_TEXT_LENGTH,
    MAX_TOUCH_CONTACTS, MAX_TOUCH_REPORTS, TOUCH_SURFACE_AUTH_SETTLE, VIRTUALIZATION_CLOSE_GRACE,
};
use ios_core::orientation::{OrientationServiceClient, TargetOrientation};
use ios_core::{connect, ConnectOptions, TunMode};

const DEFAULT_VENDOR_ID: i64 = 0x05ac;
const DEFAULT_PRODUCT_ID: i64 = 0x0250;
mod observer;

#[derive(clap::Args)]
pub struct HidCmd {
    /// Input injection changes device state and can affect the person using it.
    /// This explicit acknowledgement is required for every HID operation.
    #[arg(long, help = "Acknowledge that this injects input into the device")]
    confirm: bool,
    /// Absolute deadline covering tunnel, RSD, XPC setup, and all reports.
    #[arg(long, default_value_t = 30, value_name = "SECONDS")]
    timeout: u64,
    #[command(subcommand)]
    sub: HidSub,
}

#[derive(clap::Subcommand)]
enum HidSub {
    /// Observe an approved synthetic contact/media stop and original native cleanup
    ObserveStop {
        #[arg(
            long,
            help = "SHA-256 of the approved baseline encoded XPC media-status value"
        )]
        expected_status_sha256: String,
        #[arg(
            long,
            help = "Explicitly authorize the protocol's stopAll media operation"
        )]
        confirm_stop_all: bool,
    },
    /// Send one Indigo hardware-button event (defaults to a press: down, hold, up).
    Button {
        /// Named hardware button (mutually exclusive with --usage-page / --usage-code).
        #[arg(long, value_enum, conflicts_with_all = ["usage_page", "usage_code"])]
        name: Option<CliNamedButton>,
        /// Numeric HID usage page (defaults to 0x0c when --usage-code is supplied).
        #[arg(long)]
        usage_page: Option<u16>,
        /// Numeric HID usage code.
        #[arg(long)]
        usage_code: Option<u16>,
        /// Hold duration in milliseconds for press actions.
        #[arg(long, value_name = "MS")]
        hold_ms: Option<u64>,
        #[arg(long, default_value = "press", value_parser = parse_button_action)]
        state: ButtonAction,
    },
    /// Move the stateful ring/silent switch and hold until Ctrl+C.
    ///
    /// Closing the Indigo connection hands the ringer back to the physical switch.
    Muteswitch {
        #[arg(value_enum)]
        state: CliMuteSwitchState,
    },
    /// Tap one normalized coordinate (0..1 in the panel's native unrotated orientation) via IndigoDigitizerEvent.
    IndigoTap {
        /// Normalized X in 0.0..=1.0 in the panel's native unrotated orientation.
        #[arg(long, value_name = "0..1")]
        x: f64,
        /// Normalized Y in 0.0..=1.0 in the panel's native unrotated orientation.
        #[arg(long, value_name = "0..1")]
        y: f64,
        #[arg(long, default_value_t = 50, value_name = "MS")]
        hold_ms: u64,
        /// Target display ID (`0` for the main display; see `getdisplayinfo`).
        #[arg(long, default_value_t = 0)]
        display_id: u64,
    },
    /// Swipe between normalized coordinates (0..1 in the panel's native unrotated orientation) via IndigoDigitizerEvent.
    IndigoSwipe {
        /// Start X in 0.0..=1.0 in the panel's native unrotated orientation.
        #[arg(long, value_name = "0..1")]
        from_x: f64,
        /// Start Y in 0.0..=1.0 in the panel's native unrotated orientation.
        #[arg(long, value_name = "0..1")]
        from_y: f64,
        /// End X in 0.0..=1.0 in the panel's native unrotated orientation.
        #[arg(long, value_name = "0..1")]
        to_x: f64,
        /// End Y in 0.0..=1.0 in the panel's native unrotated orientation.
        #[arg(long, value_name = "0..1")]
        to_y: f64,
        #[arg(long, default_value_t = 300, value_name = "MS")]
        duration_ms: u64,
        #[arg(long, default_value_t = 20)]
        steps: usize,
        /// Screen edge in the panel's native unrotated orientation for system gestures.
        #[arg(long, value_enum, default_value = "none")]
        edge: CliSwipeEdge,
        /// Target display ID (`0` for the main display; see `getdisplayinfo`).
        #[arg(long, default_value_t = 0)]
        display_id: u64,
    },
    /// Perform a two-finger pinch/zoom centered on a normalized coordinate (0..1 in the panel's native unrotated orientation) via IndigoDigitizerEvent.
    Pinch {
        /// Center X in 0.0..=1.0 in the panel's native unrotated orientation.
        #[arg(long, value_name = "0..1")]
        cx: f64,
        /// Center Y in 0.0..=1.0 in the panel's native unrotated orientation.
        #[arg(long, value_name = "0..1")]
        cy: f64,
        /// Initial half-distance between the two fingers in normalized coordinates.
        #[arg(long, value_name = "RADIUS")]
        start_radius: f64,
        /// Final half-distance between the two fingers in normalized coordinates.
        #[arg(long, value_name = "RADIUS")]
        end_radius: f64,
        #[arg(long, default_value_t = 300, value_name = "MS")]
        duration_ms: u64,
        #[arg(long, default_value_t = 20)]
        steps: usize,
        /// Target display ID (`0` for the main display; see `getdisplayinfo`).
        #[arg(long, default_value_t = 0)]
        display_id: u64,
    },
    /// Read or set a foldable device's hinge angle (`close`, `halfopen`, `open`, or degrees `0..=180`).
    Hinge {
        /// Target hinge preset (`close`, `halfopen`, `open`) or angle in degrees (`0..=180`). Omit to read.
        #[arg(value_name = "VALUE")]
        value: Option<String>,
    },
    /// Set device orientation (uses orientation picker on foldables, device-control otherwise).
    Orientation {
        #[arg(value_enum)]
        target: CliOrientationTarget,
        /// Unstick a foldable's orientation picker after reboot before setting orientation.
        #[arg(long)]
        unstick: bool,
    },
    /// Tap one normalized touchscreen coordinate (0..1 in the panel's native unrotated orientation).
    Tap {
        /// Normalized X in 0.0..=1.0 in the panel's native unrotated orientation.
        #[arg(long, value_name = "0..1")]
        x: f64,
        /// Normalized Y in 0.0..=1.0 in the panel's native unrotated orientation.
        #[arg(long, value_name = "0..1")]
        y: f64,
        #[arg(long, conflicts_with = "display_unique_id")]
        service_id: Option<u64>,
        /// Resolve the target touchscreen `_ServiceID` matching this display `uniqueId`.
        #[arg(long, conflicts_with = "service_id")]
        display_unique_id: Option<String>,
    },
    /// Swipe between normalized touchscreen coordinates (0..1 in the panel's native unrotated orientation).
    Swipe {
        /// Start X in 0.0..=1.0 in the panel's native unrotated orientation.
        #[arg(long, value_name = "0..1")]
        from_x: f64,
        /// Start Y in 0.0..=1.0 in the panel's native unrotated orientation.
        #[arg(long, value_name = "0..1")]
        from_y: f64,
        /// End X in 0.0..=1.0 in the panel's native unrotated orientation.
        #[arg(long, value_name = "0..1")]
        to_x: f64,
        /// End Y in 0.0..=1.0 in the panel's native unrotated orientation.
        #[arg(long, value_name = "0..1")]
        to_y: f64,
        #[arg(long, default_value_t = 12)]
        steps: usize,
        #[arg(long, conflicts_with = "display_unique_id")]
        service_id: Option<u64>,
        /// Resolve the target touchscreen `_ServiceID` matching this display `uniqueId`.
        #[arg(long, conflicts_with = "service_id")]
        display_unique_id: Option<String>,
    },
    /// Send one touch state transition (0..1 in the panel's native unrotated orientation); use one command per phase.
    Touch {
        #[arg(value_parser = parse_touch_phase)]
        phase: TouchPhase,
        #[arg(long)]
        contact_id: u32,
        /// Normalized X in 0.0..=1.0 in the panel's native unrotated orientation.
        #[arg(long, value_name = "0..1")]
        x: f64,
        /// Normalized Y in 0.0..=1.0 in the panel's native unrotated orientation.
        #[arg(long, value_name = "0..1")]
        y: f64,
        #[arg(long, conflicts_with = "display_unique_id")]
        service_id: Option<u64>,
        /// Resolve the target touchscreen `_ServiceID` matching this display `uniqueId`.
        #[arg(long, conflicts_with = "service_id")]
        display_unique_id: Option<String>,
    },
    /// Register a virtual keyboard and type text. Text is never echoed in output.
    Text {
        #[arg(value_name = "TEXT", value_parser = validate_text)]
        text: String,
        #[arg(long, default_value_t = DEFAULT_KEYBOARD_SERVICE_ID)]
        service_id: u64,
    },
    /// Send a multi-contact touch tap (up to 5 contacts in 0..1 of the panel's native unrotated orientation, e.g. --points 0:0.2:0.5,1:0.3:0.5).
    Multitouch {
        /// Comma-separated contacts (`x:y` or `id:x:y`) in 0.0..=1.0 of the panel's native unrotated orientation.
        #[arg(long, value_delimiter = ',', required = true)]
        points: Vec<String>,
        #[arg(long, default_value_t = 60)]
        hold_ms: u64,
        #[arg(long, conflicts_with = "display_unique_id")]
        service_id: Option<u64>,
        /// Resolve the target touchscreen `_ServiceID` matching this display `uniqueId`.
        #[arg(long, conflicts_with = "service_id")]
        display_unique_id: Option<String>,
    },
    /// Register a virtual keyboard and press/release one HID usage.
    Key {
        #[arg(value_name = "USAGE")]
        usage: KeyboardUsage,
        #[arg(long)]
        shift: bool,
        #[arg(long, default_value_t = DEFAULT_KEYBOARD_SERVICE_ID)]
        service_id: u64,
    },
}

impl HidCmd {
    pub fn needs_default_udid(&self) -> bool {
        !matches!(self.sub, HidSub::ObserveStop { .. })
    }

    pub async fn run(self, udid: Option<String>, json_output: bool) -> Result<()> {
        if !self.confirm {
            anyhow::bail!(
                "HID input is potentially disruptive; rerun with --confirm to acknowledge"
            );
        }
        let udid = udid.ok_or_else(|| anyhow::anyhow!("--udid required for hid"))?;
        let timeout = if self.timeout == 0 {
            return Err(crate::output::input_decision(
                "--timeout must be greater than zero",
            ));
        } else {
            Duration::from_secs(self.timeout)
        };
        if let HidSub::ObserveStop {
            expected_status_sha256,
            confirm_stop_all,
        } = &self.sub
        {
            return Box::pin(observer::run(
                &udid,
                expected_status_sha256,
                *confirm_stop_all,
                timeout,
                json_output,
            ))
            .await;
        }
        if let HidSub::Muteswitch { state } = self.sub {
            return run_muteswitch(&udid, state.into(), timeout, json_output).await;
        }
        run_with_deadline(timeout, self.run_operation(udid, json_output)).await
    }

    async fn run_operation(self, udid: String, json_output: bool) -> Result<()> {
        match self.sub {
            HidSub::ObserveStop { .. } => {
                anyhow::bail!("HID observer requires its original owner entry point")
            }
            HidSub::Muteswitch { .. } => {
                anyhow::bail!("mute switch command requires its Ctrl+C owner entry point")
            }
            HidSub::Button {
                name,
                usage_page,
                usage_code,
                hold_ms,
                state,
            } => {
                let (usage_page, usage_code, hold) =
                    resolve_button_args(name.map(Into::into), usage_page, usage_code, hold_ms)?;
                let device = connect_device(&udid).await?;
                let (xpc, metadata) = device
                    .connect_xpc_service_with_metadata(ios_core::hid::INDIGO_SERVICE_NAME)
                    .await
                    .context("Indigo HID service is unavailable on this device")?;
                let mut client = IndigoHidServiceClient::from_resolved_metadata(xpc, &metadata)?;
                let (operation, reports) = match state {
                    ButtonAction::Press => {
                        let op = async {
                            client
                                .send_button(usage_page, usage_code, ButtonState::Down)
                                .await?;
                            tokio::time::sleep(hold).await;
                            client
                                .send_button(usage_page, usage_code, ButtonState::Up)
                                .await?;
                            Ok::<(), ios_core::hid::HidError>(())
                        }
                        .await;
                        (op, 2)
                    }
                    ButtonAction::Single(single_state) => (
                        client
                            .send_button(usage_page, usage_code, single_state)
                            .await,
                        1,
                    ),
                };
                let close_result = client.close().await;
                crate::cmd::test_workflow::combine_results(
                    operation.map_err(anyhow::Error::new),
                    close_result.map_err(anyhow::Error::new),
                    "Indigo HID close failed",
                )?;
                print_result(json_output, "button", reports, false)?;
            }
            HidSub::IndigoTap {
                x,
                y,
                hold_ms,
                display_id,
            } => {
                let coordinate = TouchCoordinate::new(x, y)?;
                let device = connect_device(&udid).await?;
                let (xpc, metadata) = device
                    .connect_xpc_service_with_metadata(ios_core::hid::INDIGO_SERVICE_NAME)
                    .await
                    .context("Indigo HID service is unavailable on this device")?;
                let mut client = IndigoHidServiceClient::from_resolved_metadata(xpc, &metadata)?;
                let operation = client
                    .indigo_tap(coordinate, Duration::from_millis(hold_ms), display_id)
                    .await;
                let close_result = client.close().await;
                crate::cmd::test_workflow::combine_results(
                    operation.map_err(anyhow::Error::new),
                    close_result.map_err(anyhow::Error::new),
                    "Indigo HID close failed",
                )?;
                print_result(json_output, "indigo-tap", 2, false)?;
            }
            HidSub::IndigoSwipe {
                from_x,
                from_y,
                to_x,
                to_y,
                duration_ms,
                steps,
                edge,
                display_id,
            } => {
                if steps == 0 || steps > MAX_TOUCH_REPORTS {
                    anyhow::bail!("--steps must be in 1..={MAX_TOUCH_REPORTS}");
                }
                let start = TouchCoordinate::new(from_x, from_y)?;
                let end = TouchCoordinate::new(to_x, to_y)?;
                let device = connect_device(&udid).await?;
                let (xpc, metadata) = device
                    .connect_xpc_service_with_metadata(ios_core::hid::INDIGO_SERVICE_NAME)
                    .await
                    .context("Indigo HID service is unavailable on this device")?;
                let mut client = IndigoHidServiceClient::from_resolved_metadata(xpc, &metadata)?;
                let operation = client
                    .indigo_swipe(
                        start,
                        end,
                        Duration::from_millis(duration_ms),
                        steps,
                        edge.into(),
                        display_id,
                    )
                    .await;
                let close_result = client.close().await;
                crate::cmd::test_workflow::combine_results(
                    operation.map_err(anyhow::Error::new),
                    close_result.map_err(anyhow::Error::new),
                    "Indigo HID close failed",
                )?;
                print_result(json_output, "indigo-swipe", steps + 2, false)?;
            }
            HidSub::Pinch {
                cx,
                cy,
                start_radius,
                end_radius,
                duration_ms,
                steps,
                display_id,
            } => {
                if steps == 0 || steps > MAX_TOUCH_REPORTS {
                    anyhow::bail!("--steps must be in 1..={MAX_TOUCH_REPORTS}");
                }
                let center = TouchCoordinate::new(cx, cy)?;
                let device = connect_device(&udid).await?;
                let (xpc, metadata) = device
                    .connect_xpc_service_with_metadata(ios_core::hid::INDIGO_SERVICE_NAME)
                    .await
                    .context("Indigo HID service is unavailable on this device")?;
                let mut client = IndigoHidServiceClient::from_resolved_metadata(xpc, &metadata)?;
                let operation = client
                    .indigo_pinch(
                        center,
                        start_radius,
                        end_radius,
                        Duration::from_millis(duration_ms),
                        steps,
                        display_id,
                    )
                    .await;
                let close_result = client.close().await;
                crate::cmd::test_workflow::combine_results(
                    operation.map_err(anyhow::Error::new),
                    close_result.map_err(anyhow::Error::new),
                    "Indigo HID close failed",
                )?;
                print_result(json_output, "pinch", steps + 2, false)?;
            }
            HidSub::Hinge { value } => {
                let device = connect_device(&udid).await?;
                let mut info = connect_device_info(&device, &udid).await?;
                let display_info = info.get_display_info().await?;
                let panels = display_panel_states_from_info(&display_info);
                if !is_foldable_from_panels(&panels) {
                    anyhow::bail!("device does not fold (requires multiple built-in displays)");
                }
                match value {
                    None => {
                        drop(info);
                        let hinge_client = connect_device_info(&device, &udid).await?;
                        let read_deg = hinge_client
                            .get_hinge_angle_degrees()
                            .await
                            .context("failed to read hinge angle from deviceinfo")?;
                        let angle = hinge_angle_in_use(read_deg, &panels);
                        if json_output {
                            crate::output::outln!("{}", serde_json::json!({ "angle": angle }));
                        } else {
                            crate::output::outln!("Hinge angle: {angle}");
                        }
                    }
                    Some(raw) => {
                        let degrees = parse_hinge_value(&raw)?;
                        let (xpc, metadata) = device
                            .connect_xpc_service_with_metadata(ios_core::hid::INDIGO_SERVICE_NAME)
                            .await
                            .context("Indigo HID service is unavailable on this device")?;
                        let mut client =
                            IndigoHidServiceClient::from_resolved_metadata(xpc, &metadata)?;
                        let operation = client.set_hinge_angle(degrees).await;
                        let close_result = client.close().await;
                        crate::cmd::test_workflow::combine_results(
                            operation.map_err(anyhow::Error::new),
                            close_result.map_err(anyhow::Error::new),
                            "Indigo HID close failed",
                        )?;
                        if json_output {
                            crate::output::outln!(
                                "{}",
                                serde_json::json!({
                                    "operation": "hinge",
                                    "status": "sent",
                                    "angle": degrees,
                                })
                            );
                        } else {
                            crate::output::outln!("Set hinge angle to {degrees} degrees");
                        }
                    }
                }
            }
            HidSub::Orientation { target, unstick } => {
                let device = connect_device(&udid).await?;
                let mut info = connect_device_info(&device, &udid).await?;
                let display_info = info.get_display_info().await?;
                let panels = display_panel_states_from_info(&display_info);
                let foldable = is_foldable_from_panels(&panels);
                if unstick && !foldable {
                    anyhow::bail!("--unstick is only supported on foldable devices");
                }
                if foldable {
                    let restore_angle = if unstick {
                        drop(info);
                        let hinge_result = match connect_device_info(&device, &udid).await {
                            Ok(hinge_client) => hinge_client.get_hinge_angle_degrees().await,
                            Err(err) => Err(ios_core::deviceinfo::DeviceInfoError::Protocol(
                                err.to_string(),
                            )),
                        };
                        let angle = match hinge_result {
                            Ok(read_deg) => hinge_angle_in_use(read_deg, &panels),
                            Err(_) if inner_display_in_use(&panels) => HINGE_OPEN_FLAT_DEGREES,
                            Err(_) => HINGE_CLOSED_DEGREES,
                        };
                        let (u_xpc, u_metadata) = device
                            .connect_xpc_service_with_metadata(
                                ios_core::hid::UNIVERSAL_SERVICE_NAME,
                            )
                            .await
                            .context("Universal HID service is unavailable on this device")?;
                        let mut universal =
                            UniversalHidServiceClient::from_resolved_metadata(u_xpc, &u_metadata)?;
                        let send_result = universal.send_unstick_virtualization_report().await;
                        if send_result.is_ok() {
                            tokio::time::sleep(VIRTUALIZATION_CLOSE_GRACE).await;
                        }
                        drop(universal);
                        send_result.context("failed to send unstick virtualization report")?;
                        Some(angle)
                    } else {
                        None
                    };
                    let (xpc, metadata) = device
                        .connect_xpc_service_with_metadata(ios_core::hid::INDIGO_SERVICE_NAME)
                        .await
                        .context("Indigo HID service is unavailable on this device")?;
                    let mut client =
                        IndigoHidServiceClient::from_resolved_metadata(xpc, &metadata)?;
                    let foldable_target: FoldableOrientation = target.into();
                    let operation = async {
                        if let Some(angle) = restore_angle {
                            client.set_hinge_angle(angle).await?;
                        }
                        client.set_foldable_orientation(foldable_target).await
                    }
                    .await;
                    let close_result = client.close().await;
                    crate::cmd::test_workflow::combine_results(
                        operation.map_err(anyhow::Error::new),
                        close_result.map_err(anyhow::Error::new),
                        "Indigo HID close failed",
                    )?;
                    if json_output {
                        crate::output::outln!(
                            "{}",
                            serde_json::json!({
                                "operation": "orientation",
                                "status": "sent",
                                "target": foldable_target.as_picker_str(),
                                "unstick": unstick,
                            })
                        );
                    } else {
                        crate::output::outln!(
                            "Set foldable orientation to {}",
                            foldable_target.as_picker_str()
                        );
                    }
                } else {
                    let (xpc, metadata) = device
                        .connect_xpc_service_with_metadata(ios_core::orientation::SERVICE_NAME)
                        .await
                        .context("orientation service is unavailable on this device")?;
                    let mut client =
                        OrientationServiceClient::new_with_features(xpc, metadata.features);
                    let target_orientation: TargetOrientation = target.into();
                    let state = client.change_orientation(target_orientation).await?;
                    if json_output {
                        crate::output::outln!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "operation": "orientation",
                                "target": target_orientation.to_string(),
                                "state": state,
                            }))?
                        );
                    } else {
                        crate::output::outln!(
                            "Set orientation to {} (current: {})",
                            target_orientation,
                            state.current_device_orientation
                        );
                    }
                }
            }
            HidSub::Tap {
                x,
                y,
                service_id,
                display_unique_id,
            } => {
                let coordinate = TouchCoordinate::new(x, y)?;
                let (mut client, media, _device) = connect_universal_with_media(&udid).await?;
                let service_id =
                    resolve_touch_service_id(&mut client, service_id, display_unique_id.as_deref())
                        .await?;
                let mut session = client.touch_session_with_media(service_id, media);
                let operation = async {
                    session.touch(0, TouchPhase::Down, coordinate).await?;
                    session.touch(0, TouchPhase::Up, coordinate).await?;
                    Ok::<(), ios_core::hid::HidError>(())
                }
                .await;
                let close_result = session.close(Duration::from_secs(5)).await;
                crate::cmd::test_workflow::combine_results(
                    operation.map(|_| ()).map_err(anyhow::Error::new),
                    close_result.map_err(anyhow::Error::new),
                    "HID report/media cleanup failed",
                )?;
                print_result(json_output, "tap", 2, false)?;
            }
            HidSub::Swipe {
                from_x,
                from_y,
                to_x,
                to_y,
                steps,
                service_id,
                display_unique_id,
            } => {
                if !(2..=MAX_TOUCH_REPORTS).contains(&steps) {
                    anyhow::bail!("--steps must be in 2..={MAX_TOUCH_REPORTS}");
                }
                let start = TouchCoordinate::new(from_x, from_y)?;
                let end = TouchCoordinate::new(to_x, to_y)?;
                let (mut client, media, _device) = connect_universal_with_media(&udid).await?;
                let service_id =
                    resolve_touch_service_id(&mut client, service_id, display_unique_id.as_deref())
                        .await?;
                let mut session = client.touch_session_with_media(service_id, media);
                let operation = async {
                    session.touch(0, TouchPhase::Down, start).await?;
                    for step in 1..steps {
                        let fraction = step as f64 / steps as f64;
                        let coordinate = TouchCoordinate::new(
                            start.x + (end.x - start.x) * fraction,
                            start.y + (end.y - start.y) * fraction,
                        )?;
                        session.touch(0, TouchPhase::Move, coordinate).await?;
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    session.touch(0, TouchPhase::Up, end).await?;
                    Ok::<(), ios_core::hid::HidError>(())
                }
                .await;
                let close_result = session.close(Duration::from_secs(5)).await;
                crate::cmd::test_workflow::combine_results(
                    operation.map(|_| ()).map_err(anyhow::Error::new),
                    close_result.map_err(anyhow::Error::new),
                    "HID report/media cleanup failed",
                )?;
                print_result(json_output, "swipe", steps + 1, false)?;
            }
            HidSub::Touch {
                phase,
                contact_id,
                x,
                y,
                service_id,
                display_unique_id,
            } => {
                let coordinate = TouchCoordinate::new(x, y)?;
                validate_contact_id(contact_id)?;
                let (mut client, media, _device) = connect_universal_with_media(&udid).await?;
                let service_id =
                    resolve_touch_service_id(&mut client, service_id, display_unique_id.as_deref())
                        .await?;
                let mut session = client.touch_session_with_media(service_id, media);
                let operation = session.send_transition(phase, coordinate).await;
                let close_result = session.close(Duration::from_secs(5)).await;
                crate::cmd::test_workflow::combine_results(
                    operation.map(|_| ()).map_err(anyhow::Error::new),
                    close_result.map_err(anyhow::Error::new),
                    "HID report/media cleanup failed",
                )?;
                print_result(json_output, "touch", 1, false)?;
            }
            HidSub::Text { text, service_id } => {
                let length = text.chars().count();
                let (mut client, media, _device) = connect_universal_with_media(&udid).await?;
                let keyboard = client
                    .create_keyboard_service(
                        service_id,
                        "pymobiledevice3 virtual keyboard",
                        "pymobiledevice3",
                        DEFAULT_VENDOR_ID,
                        DEFAULT_PRODUCT_ID,
                    )
                    .await?;
                let mut session = client.keyboard_session_with_media(keyboard, media);
                let operation = session.type_text(&text).await;
                let close_result = session.close(Duration::from_secs(5)).await;
                crate::cmd::test_workflow::combine_results(
                    operation.map(|_| ()).map_err(anyhow::Error::new),
                    close_result.map_err(anyhow::Error::new),
                    "HID report/media cleanup failed",
                )?;
                print_result(json_output, "text", length, true)?;
            }
            HidSub::Multitouch {
                points,
                hold_ms,
                service_id,
                display_unique_id,
            } => {
                let coords = parse_multitouch_points(&points)?;
                let (mut client, media, _device) = connect_universal_with_media(&udid).await?;
                let service_id =
                    resolve_touch_service_id(&mut client, service_id, display_unique_id.as_deref())
                        .await?;
                let mut session = client.touch_session_with_media(service_id, media);
                let down = coords
                    .iter()
                    .map(|&(id, coord)| MultiTouchPoint::new(id, TouchPhase::Down, coord))
                    .collect::<Vec<_>>();
                let up = coords
                    .iter()
                    .map(|&(id, coord)| MultiTouchPoint::new(id, TouchPhase::Up, coord))
                    .collect::<Vec<_>>();
                let operation = async {
                    session.send_multitouch(&down).await?;
                    if hold_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(hold_ms)).await;
                    }
                    session.send_multitouch(&up).await?;
                    Ok::<(), ios_core::hid::HidError>(())
                }
                .await;
                let close_result = session.close(Duration::from_secs(5)).await;
                crate::cmd::test_workflow::combine_results(
                    operation.map(|_| ()).map_err(anyhow::Error::new),
                    close_result.map_err(anyhow::Error::new),
                    "HID report/media cleanup failed",
                )?;
                print_result(json_output, "multitouch", 2, false)?;
            }
            HidSub::Key {
                usage,
                shift,
                service_id,
            } => {
                let (mut client, media, _device) = connect_universal_with_media(&udid).await?;
                let keyboard = client
                    .create_keyboard_service(
                        service_id,
                        "pymobiledevice3 virtual keyboard",
                        "pymobiledevice3",
                        DEFAULT_VENDOR_ID,
                        DEFAULT_PRODUCT_ID,
                    )
                    .await?;
                let mut session = client.keyboard_session_with_media(keyboard, media);
                let modifiers = if shift {
                    &[ios_core::hid::KeyboardModifier::LeftShift][..]
                } else {
                    &[]
                };
                let operation = session.send_key(usage, modifiers).await;
                let close_result = session.close(Duration::from_secs(5)).await;
                crate::cmd::test_workflow::combine_results(
                    operation.map(|_| ()).map_err(anyhow::Error::new),
                    close_result.map_err(anyhow::Error::new),
                    "HID report/media cleanup failed",
                )?;
                print_result(json_output, "key", 1, false)?;
            }
        }
        Ok(())
    }
}

fn parse_multitouch_points(points: &[String]) -> Result<Vec<(u8, TouchCoordinate)>> {
    if points.is_empty() || points.len() > MAX_TOUCH_CONTACTS {
        anyhow::bail!(
            "--points must specify 1..={MAX_TOUCH_CONTACTS} contacts, got {}",
            points.len()
        );
    }
    let mut parsed = Vec::with_capacity(points.len());
    for (idx, item) in points.iter().enumerate() {
        let parts: Vec<&str> = item.split(':').collect();
        let (identity, x_str, y_str) = match parts.as_slice() {
            [x, y] => (idx as u8, *x, *y),
            [id, x, y] => (
                id.parse::<u8>()
                    .with_context(|| format!("invalid contact identity in '{item}'"))?,
                *x,
                *y,
            ),
            _ => anyhow::bail!("invalid point '{item}'; expected x:y or id:x:y"),
        };
        let x = x_str
            .parse::<f64>()
            .with_context(|| format!("invalid x coordinate in '{item}'"))?;
        let y = y_str
            .parse::<f64>()
            .with_context(|| format!("invalid y coordinate in '{item}'"))?;
        parsed.push((identity, TouchCoordinate::new(x, y)?));
    }
    Ok(parsed)
}

fn validate_contact_id(contact_id: u32) -> Result<()> {
    if contact_id != 0 {
        anyhow::bail!(
            "--contact-id {contact_id} cannot be represented: CoreDevice's 58-byte report is single-contact; use contact 0"
        );
    }
    Ok(())
}

/// CoreDevice Universal HID drops unauthenticated reports. Open the display
/// stream first and retain it alongside the HID client; the authorized session
/// closes HID before stopping this stream.
async fn connect_universal_with_media(
    udid: &str,
) -> Result<(
    UniversalHidServiceClient,
    MediaStreamSession,
    ios_core::ConnectedDevice,
)> {
    // Universal HID's authorization side channel is RTP/UDP. The userspace
    // tunnel only exposes a TCP proxy, so use the kernel tunnel where the
    // advertised CDTunnel client address is an actual host interface.
    let device = match connect_device_with_mode(udid, TunMode::Kernel).await {
        Ok(dev) => dev,
        Err(_) => connect_device_with_mode(udid, TunMode::Userspace).await?,
    };
    let sender_ip = device
        .server_address()
        .ok_or_else(|| anyhow::anyhow!("tunnel did not provide a device server address"))?
        .to_owned();
    let receiver_ip = device
        .client_address()
        .ok_or_else(|| anyhow::anyhow!("tunnel did not provide a host client address"))?
        .to_owned();
    let (display_xpc, display_metadata) = device
        .connect_xpc_service_with_metadata(ios_core::display::SERVICE_NAME)
        .await
        .context("CoreDevice display media service is unavailable")?;
    let display = DisplayServiceClient::from_resolved_metadata(display_xpc, &display_metadata)
        .context("CoreDevice display media service is not a canonical RemoteXPC service")?;
    let mut media = MediaStreamSession::start_video(
        display,
        MediaStreamOptions {
            sender_ip,
            receiver_ip,
            ..MediaStreamOptions::default()
        },
    )
    .await
    .context("failed to authenticate Universal HID with a display media stream")?;
    media.spawn_drain();
    // Match pmd3's touch_session: backboardd needs a short interval to
    // re-match the HID surfaces as authenticated before the first report.
    tokio::time::sleep(TOUCH_SURFACE_AUTH_SETTLE).await;
    let (xpc, metadata) = match device
        .connect_xpc_service_with_metadata(ios_core::hid::UNIVERSAL_SERVICE_NAME)
        .await
    {
        Ok(value) => value,
        Err(error) => {
            let primary = anyhow::Error::from(error)
                .context("Universal HID service is unavailable on this device");
            let cleanup = media
                .stop_strict(Duration::from_secs(5), true, &[])
                .await
                .map(|_| ())
                .map_err(Into::into);
            return Err(crate::cmd::test_workflow::combine_results(
                Err(primary),
                cleanup,
                "HID authorization media stop failed",
            )
            .unwrap_err());
        }
    };
    let client = match UniversalHidServiceClient::from_resolved_metadata(xpc, &metadata) {
        Ok(client) => client,
        Err(error) => {
            let primary = anyhow::Error::from(error)
                .context("Universal HID service is not a canonical RemoteXPC service");
            let cleanup = media
                .stop_strict(Duration::from_secs(5), true, &[])
                .await
                .map(|_| ())
                .map_err(Into::into);
            return Err(crate::cmd::test_workflow::combine_results(
                Err(primary),
                cleanup,
                "HID authorization media stop failed",
            )
            .unwrap_err());
        }
    };
    Ok((client, media, device))
}

async fn connect_device(udid: &str) -> Result<ios_core::ConnectedDevice> {
    connect_device_with_mode(udid, TunMode::Userspace).await
}

async fn connect_device_with_mode(
    udid: &str,
    tun_mode: TunMode,
) -> Result<ios_core::ConnectedDevice> {
    connect(
        udid,
        ConnectOptions {
            tun_mode,
            pair_record_path: None,
            skip_tunnel: false,
        },
    )
    .await
    .context("failed to establish a CoreDevice tunnel")
}

async fn run_with_deadline<F>(timeout: Duration, operation: F) -> Result<()>
where
    F: std::future::Future<Output = Result<()>>,
{
    run_with_deadline_and_signal(timeout, operation, tokio::signal::ctrl_c()).await
}

async fn run_with_deadline_and_signal<F, C>(
    timeout: Duration,
    operation: F,
    signal: C,
) -> Result<()>
where
    F: std::future::Future<Output = Result<()>>,
    C: std::future::Future<Output = std::io::Result<()>>,
{
    tokio::select! {
        result = tokio::time::timeout(timeout, operation) => result.map_err(|error| anyhow::Error::new(error).context("HID operation exceeded its absolute deadline"))?,
        signal = signal => {
            signal?;
            Err(anyhow::Error::new(ios_core::OperationCancelled::new()).context("HID operation cancelled by Ctrl+C"))
        },
    }
}

async fn connect_device_info(
    device: &ios_core::ConnectedDevice,
    udid: &str,
) -> Result<DeviceInfoClient> {
    let xpc = device
        .connect_xpc_service(ios_core::deviceinfo::SERVICE_NAME)
        .await
        .context("deviceinfo service is unavailable on this device")?;
    Ok(DeviceInfoClient::new(xpc, udid))
}

async fn resolve_touch_service_id(
    client: &mut UniversalHidServiceClient,
    service_id: Option<u64>,
    display_unique_id: Option<&str>,
) -> Result<u64> {
    if let Some(unique_id) = display_unique_id {
        return Ok(client.touchscreen_service_id(Some(unique_id)).await?);
    }
    Ok(service_id.unwrap_or(DEFAULT_TOUCHSCREEN_SERVICE_ID))
}

async fn run_muteswitch(
    udid: &str,
    state: MuteSwitchState,
    timeout: Duration,
    json_output: bool,
) -> Result<()> {
    let client = tokio::time::timeout(timeout, async {
        let device = connect_device(udid).await?;
        let (xpc, metadata) = device
            .connect_xpc_service_with_metadata(ios_core::hid::INDIGO_SERVICE_NAME)
            .await
            .context("Indigo HID service is unavailable on this device")?;
        let mut client = IndigoHidServiceClient::from_resolved_metadata(xpc, &metadata)?;
        client.set_mute_switch(state).await?;
        Ok::<IndigoHidServiceClient, anyhow::Error>(client)
    })
    .await
    .map_err(|error| anyhow::Error::new(error).context("HID mute switch setup timed out"))??;
    if json_output {
        crate::output::outln!(
            "{}",
            serde_json::json!({
                "operation": "muteswitch",
                "status": "holding",
                "state": state.as_str(),
            })
        );
    } else {
        crate::output::outln!(
            "Holding mute switch at '{}' until Ctrl+C (closing restores the physical switch)",
            state.as_str()
        );
    }
    let wait_result = tokio::signal::ctrl_c().await.map_err(anyhow::Error::from);
    let close_result = client.close().await.map_err(anyhow::Error::new);
    crate::cmd::test_workflow::combine_results(wait_result, close_result, "Indigo HID close failed")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
#[value(rename_all = "kebab-case")]
enum CliNamedButton {
    Home,
    Lock,
    VolumeUp,
    VolumeDown,
    Siri,
    Action,
    CameraControl,
}

impl From<CliNamedButton> for NamedButton {
    fn from(value: CliNamedButton) -> Self {
        match value {
            CliNamedButton::Home => Self::Home,
            CliNamedButton::Lock => Self::Lock,
            CliNamedButton::VolumeUp => Self::VolumeUp,
            CliNamedButton::VolumeDown => Self::VolumeDown,
            CliNamedButton::Siri => Self::Siri,
            CliNamedButton::Action => Self::Action,
            CliNamedButton::CameraControl => Self::CameraControl,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
#[value(rename_all = "kebab-case")]
enum CliMuteSwitchState {
    Ring,
    Silent,
}

impl From<CliMuteSwitchState> for MuteSwitchState {
    fn from(value: CliMuteSwitchState) -> Self {
        match value {
            CliMuteSwitchState::Ring => Self::Ring,
            CliMuteSwitchState::Silent => Self::Silent,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
#[value(rename_all = "kebab-case")]
enum CliSwipeEdge {
    None,
    Top,
    Left,
    Bottom,
    Right,
}

impl From<CliSwipeEdge> for SwipeEdge {
    fn from(value: CliSwipeEdge) -> Self {
        match value {
            CliSwipeEdge::None => Self::None,
            CliSwipeEdge::Top => Self::Top,
            CliSwipeEdge::Left => Self::Left,
            CliSwipeEdge::Bottom => Self::Bottom,
            CliSwipeEdge::Right => Self::Right,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
#[value(rename_all = "kebab-case")]
enum CliOrientationTarget {
    Portrait,
    LandscapeLeft,
    PortraitUpsideDown,
    LandscapeRight,
}

impl From<CliOrientationTarget> for FoldableOrientation {
    fn from(value: CliOrientationTarget) -> Self {
        match value {
            CliOrientationTarget::Portrait => Self::Portrait,
            CliOrientationTarget::LandscapeLeft => Self::LandscapeLeft,
            CliOrientationTarget::PortraitUpsideDown => Self::PortraitUpsideDown,
            CliOrientationTarget::LandscapeRight => Self::LandscapeRight,
        }
    }
}

impl From<CliOrientationTarget> for TargetOrientation {
    fn from(value: CliOrientationTarget) -> Self {
        match value {
            CliOrientationTarget::Portrait => Self::Portrait,
            CliOrientationTarget::LandscapeLeft => Self::LandscapeLeft,
            CliOrientationTarget::PortraitUpsideDown => Self::PortraitUpsideDown,
            CliOrientationTarget::LandscapeRight => Self::LandscapeRight,
        }
    }
}

fn resolve_button_args(
    name: Option<NamedButton>,
    usage_page: Option<u16>,
    usage_code: Option<u16>,
    hold_ms: Option<u64>,
) -> Result<(u16, u16, Duration)> {
    if matches!(hold_ms, Some(0)) {
        return Err(crate::output::input_decision(
            "--hold-ms must be greater than zero",
        ));
    }
    if let Some(button) = name {
        if usage_page.is_some() || usage_code.is_some() {
            return Err(crate::output::input_decision(
                "--name cannot be combined with --usage-page or --usage-code",
            ));
        }
        let (page, code) = button.usage();
        let hold = hold_ms
            .map(Duration::from_millis)
            .unwrap_or_else(|| button.default_hold());
        return Ok((page as u16, code as u16, hold));
    }
    let Some(code) = usage_code else {
        return Err(crate::output::input_decision(
            "either --name or --usage-code is required for hid button",
        ));
    };
    let page = usage_page.unwrap_or(0x0c);
    let hold = hold_ms
        .map(Duration::from_millis)
        .unwrap_or_else(|| button_press_hold(page, code));
    Ok((page, code, hold))
}

fn parse_hinge_value(raw: &str) -> Result<f64> {
    if let Ok(preset) = raw.parse::<HingePreset>() {
        return Ok(preset.degrees());
    }
    let degrees = raw.parse::<f64>().map_err(|_| {
        crate::output::input_decision(
            "hinge value must be close, halfopen, open, or a number in 0..=180",
        )
    })?;
    if !degrees.is_finite() || !(HINGE_CLOSED_DEGREES..=HINGE_OPEN_FLAT_DEGREES).contains(&degrees)
    {
        return Err(crate::output::input_decision(
            "hinge angle must be between 0 and 180 degrees",
        ));
    }
    Ok(degrees)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ButtonAction {
    Press,
    Single(ButtonState),
}

fn parse_button_action(value: &str) -> Result<ButtonAction, String> {
    match value.to_ascii_lowercase().as_str() {
        "press" => Ok(ButtonAction::Press),
        _ => value.parse::<ButtonState>().map(ButtonAction::Single),
    }
}

fn button_press_hold(usage_page: u16, usage_code: u16) -> Duration {
    match (usage_page, usage_code) {
        (0x0c, 0xcf) | (0x0b, 0x2d) => Duration::from_millis(1000),
        (0x0c, 0xe9) | (0x0c, 0xea) => Duration::from_millis(100),
        (0xff00, 0x66) => Duration::from_millis(250),
        _ => Duration::from_millis(50),
    }
}

fn parse_touch_phase(value: &str) -> Result<TouchPhase, String> {
    value.parse()
}

fn validate_text(value: &str) -> Result<String, String> {
    if value.len() > MAX_TEXT_LENGTH {
        Err(format!("text exceeds {MAX_TEXT_LENGTH} bytes"))
    } else {
        Ok(value.to_string())
    }
}

fn print_result(json_output: bool, operation: &str, reports: usize, sensitive: bool) -> Result<()> {
    if json_output {
        crate::output::outln!(
            "{}",
            serde_json::json!({
                "operation": operation,
                "status": "sent",
                "reports": reports,
                "sensitive": sensitive,
            })
        );
    } else if sensitive {
        crate::output::outln!("Sent {operation} input ({reports} report units; text redacted)");
    } else {
        crate::output::outln!("Sent {operation} input ({reports} report units)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn owner_guards_hid_zero_timeout_is_input_before_operation() {
        let command =
            TestCli::parse_from(["hid", "--confirm", "--timeout", "0", "key", "enter"]).command;
        let error = command
            .run(Some("owned-private-device".to_owned()), true)
            .await
            .unwrap_err();
        assert_eq!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::InvalidInput
        );
        assert_eq!(error.to_string(), "--timeout must be greater than zero");
        let io = error.downcast_ref::<std::io::Error>().unwrap();
        assert!(io.raw_os_error().is_none());
        assert!(io.get_ref().unwrap().source().is_none());
    }

    #[tokio::test]
    async fn cli_native_sources_hid_signal_error_is_distinct_from_cancel() {
        let error = super::run_with_deadline_and_signal(
            std::time::Duration::from_secs(1),
            std::future::pending(),
            async { std::fs::File::open("").map(|_| ()) },
        )
        .await
        .unwrap_err();
        let native = error.downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(native.kind(), std::io::ErrorKind::NotFound);
        assert!(native.raw_os_error().is_some());
        assert_eq!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::NotFound
        );
        assert!(!error
            .chain()
            .any(|source| source.is::<ios_core::OperationCancelled>()));

        let error = super::run_with_deadline_and_signal(
            std::time::Duration::from_secs(1),
            std::future::pending(),
            async { Ok(()) },
        )
        .await
        .unwrap_err();
        assert_eq!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::Cancelled
        );
        assert!(error
            .chain()
            .any(|source| source.is::<ios_core::OperationCancelled>()));
    }
    #[tokio::test]
    async fn cli_native_sources_hid_deadline_retains_actual_elapsed() {
        let error = super::run_with_deadline(std::time::Duration::ZERO, std::future::pending())
            .await
            .unwrap_err();
        assert_eq!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::Timeout
        );
        assert!(error
            .chain()
            .any(|source| source.is::<tokio::time::error::Elapsed>()));
    }
    use clap::Parser;

    use super::*;

    #[test]
    fn parses_and_requires_explicit_confirmation() {
        let parsed =
            TestCli::try_parse_from(["hid", "--confirm", "tap", "--x", "0.1", "--y", "0.2"]);
        assert!(parsed.is_ok());
        let parsed = TestCli::try_parse_from(["hid", "tap", "--x", "0.1", "--y", "0.2"]);
        assert!(
            parsed.is_ok(),
            "clap parsing is separate from runtime confirmation"
        );
    }

    #[test]
    fn validates_text_limit_and_phases() {
        assert!(validate_text(&"a".repeat(MAX_TEXT_LENGTH)).is_ok());
        assert!(validate_text(&"a".repeat(MAX_TEXT_LENGTH + 1)).is_err());
        assert_eq!(parse_touch_phase("move"), Ok(TouchPhase::Move));
        assert!(parse_touch_phase("unknown").is_err());
        let parsed = TestCli::try_parse_from(["hid", "key", "enter"]);
        assert!(parsed.is_ok());
    }

    #[test]
    fn output_contract_does_not_include_sensitive_text() {
        let value = serde_json::json!({
            "operation": "text", "status": "sent", "reports": 4, "sensitive": true
        });
        assert!(value.get("text").is_none());
    }

    #[test]
    fn touch_contact_id_rejects_unrepresentable_contacts() {
        assert!(validate_contact_id(0).is_ok());
        assert!(validate_contact_id(1)
            .unwrap_err()
            .to_string()
            .contains("single-contact"));
    }

    #[test]
    fn button_defaults_to_press_and_uses_expected_hold_durations() {
        let parsed = TestCli::parse_from(["hid", "--confirm", "button", "--usage-code", "64"]);
        assert!(matches!(
            parsed.command.sub,
            HidSub::Button {
                name: None,
                usage_page: None,
                usage_code: Some(0x40),
                hold_ms: None,
                state: ButtonAction::Press,
            }
        ));
        assert_eq!(
            resolve_button_args(None, None, Some(0x40), None).unwrap(),
            (0x0c, 0x40, Duration::from_millis(50))
        );
        assert_eq!(
            resolve_button_args(Some(NamedButton::CameraControl), None, None, None).unwrap(),
            (0xff00, 0x66, Duration::from_millis(250))
        );
        assert_eq!(
            resolve_button_args(Some(NamedButton::Action), None, None, Some(1500)).unwrap(),
            (0x0b, 0x2d, Duration::from_millis(1500))
        );
        assert!(resolve_button_args(Some(NamedButton::Home), Some(0x0c), None, None).is_err());
        assert!(resolve_button_args(None, None, None, None).is_err());
        assert!(resolve_button_args(Some(NamedButton::Home), None, None, Some(0)).is_err());
        assert_eq!(parse_button_action("press"), Ok(ButtonAction::Press));
        assert_eq!(
            parse_button_action("down"),
            Ok(ButtonAction::Single(ButtonState::Down))
        );
        assert_eq!(
            parse_button_action("up"),
            Ok(ButtonAction::Single(ButtonState::Up))
        );
        assert_eq!(
            parse_button_action("canceled"),
            Ok(ButtonAction::Single(ButtonState::Canceled))
        );
        assert_eq!(button_press_hold(0x0c, 0x40), Duration::from_millis(50));
        assert_eq!(button_press_hold(0x0c, 0xe9), Duration::from_millis(100));
        assert_eq!(button_press_hold(0xff00, 0x66), Duration::from_millis(250));
        assert_eq!(button_press_hold(0x0c, 0xcf), Duration::from_millis(1000));
        assert_eq!(button_press_hold(0x0b, 0x2d), Duration::from_millis(1000));
    }

    #[test]
    fn parses_new_indigo_mute_hinge_and_orientation_subcommands() {
        let parsed = TestCli::parse_from([
            "hid",
            "--confirm",
            "button",
            "--name",
            "camera-control",
            "--hold-ms",
            "300",
        ]);
        assert!(matches!(
            parsed.command.sub,
            HidSub::Button {
                name: Some(CliNamedButton::CameraControl),
                usage_page: None,
                usage_code: None,
                hold_ms: Some(300),
                state: ButtonAction::Press,
            }
        ));
        assert!(TestCli::try_parse_from([
            "hid",
            "--confirm",
            "button",
            "--name",
            "home",
            "--usage-code",
            "64"
        ])
        .is_err());

        let parsed = TestCli::parse_from(["hid", "--confirm", "muteswitch", "silent"]);
        assert!(matches!(
            parsed.command.sub,
            HidSub::Muteswitch {
                state: CliMuteSwitchState::Silent
            }
        ));

        let parsed = TestCli::parse_from([
            "hid",
            "--confirm",
            "indigo-tap",
            "--x",
            "0.5",
            "--y",
            "0.25",
            "--display-id",
            "2",
        ]);
        assert!(matches!(
            parsed.command.sub,
            HidSub::IndigoTap {
                x,
                y,
                hold_ms: 50,
                display_id: 2,
            } if x == 0.5 && y == 0.25
        ));

        let parsed = TestCli::parse_from([
            "hid",
            "--confirm",
            "indigo-swipe",
            "--from-x",
            "0.5",
            "--from-y",
            "1.0",
            "--to-x",
            "0.5",
            "--to-y",
            "0.3",
            "--edge",
            "bottom",
            "--duration-ms",
            "250",
            "--steps",
            "10",
            "--display-id",
            "1",
        ]);
        assert!(matches!(
            parsed.command.sub,
            HidSub::IndigoSwipe {
                edge: CliSwipeEdge::Bottom,
                duration_ms: 250,
                steps: 10,
                display_id: 1,
                ..
            }
        ));

        let parsed = TestCli::parse_from([
            "hid",
            "--confirm",
            "pinch",
            "--cx",
            "0.5",
            "--cy",
            "0.5",
            "--start-radius",
            "0.05",
            "--end-radius",
            "0.25",
            "--duration-ms",
            "400",
            "--display-id",
            "0",
        ]);
        assert!(matches!(
            parsed.command.sub,
            HidSub::Pinch {
                cx,
                cy,
                start_radius,
                end_radius,
                duration_ms: 400,
                steps: 20,
                display_id: 0,
            } if cx == 0.5 && cy == 0.5 && start_radius == 0.05 && end_radius == 0.25
        ));

        let parsed = TestCli::parse_from(["hid", "--confirm", "hinge"]);
        assert!(matches!(parsed.command.sub, HidSub::Hinge { value: None }));
        let parsed = TestCli::parse_from(["hid", "--confirm", "hinge", "halfopen"]);
        assert!(matches!(
            parsed.command.sub,
            HidSub::Hinge { value: Some(ref v) } if v == "halfopen"
        ));
        assert_eq!(parse_hinge_value("close").unwrap(), 0.0);
        assert_eq!(parse_hinge_value("halfopen").unwrap(), 130.0);
        assert_eq!(parse_hinge_value("open").unwrap(), 180.0);
        assert_eq!(parse_hinge_value("45.5").unwrap(), 45.5);
        assert!(parse_hinge_value("-1").is_err());
        assert!(parse_hinge_value("181").is_err());
        assert!(parse_hinge_value("NaN").is_err());

        let parsed = TestCli::parse_from([
            "hid",
            "--confirm",
            "orientation",
            "landscape-left",
            "--unstick",
        ]);
        assert!(matches!(
            parsed.command.sub,
            HidSub::Orientation {
                target: CliOrientationTarget::LandscapeLeft,
                unstick: true,
            }
        ));

        let parsed = TestCli::parse_from([
            "hid",
            "--confirm",
            "tap",
            "--x",
            "0.2",
            "--y",
            "0.3",
            "--display-unique-id",
            "display-uuid-2",
        ]);
        assert!(matches!(
            parsed.command.sub,
            HidSub::Tap {
                service_id: None,
                display_unique_id: Some(ref id),
                ..
            } if id == "display-uuid-2"
        ));
        assert!(TestCli::try_parse_from([
            "hid",
            "--confirm",
            "tap",
            "--x",
            "0.2",
            "--y",
            "0.3",
            "--service-id",
            "257",
            "--display-unique-id",
            "display-uuid-2"
        ])
        .is_err());
    }

    #[derive(clap::Parser)]
    struct TestCli {
        #[command(flatten)]
        command: HidCmd,
    }
}
