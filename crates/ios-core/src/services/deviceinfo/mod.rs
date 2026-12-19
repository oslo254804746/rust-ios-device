//! iOS 17+ CoreDevice device info service via XPC/RSD.

crate::redaction::error_debug!(DeviceInfoError);

#[cfg(feature = "tunnel")]
use futures_util::StreamExt;
use indexmap::IndexMap;

use crate::xpc::{XpcClient, XpcError, XpcValue};

pub const SERVICE_NAME: &str = "com.apple.coredevice.deviceinfo";

pub const FEATURE_GET_DEVICE_INFO: &str = "com.apple.coredevice.feature.getdeviceinfo";
pub const FEATURE_GET_DISPLAY_INFO: &str = "com.apple.coredevice.feature.getdisplayinfo";
pub const FEATURE_DISPLAY_INFO_UPDATES: &str = "com.apple.coredevice.feature.displayinfoupdates";
pub const FEATURE_STREAM_STANDBY_STATE: &str = "com.apple.coredevice.feature.streamstandbystate";
pub const FEATURE_GET_AUTH_LISTING_IDENTIFIERS: &str =
    "com.apple.coredevice.feature.getauthlistingidentifiers";
pub const FEATURE_MONITOR_MOTION: &str = "com.apple.coredevice.feature.monitormotion";
#[cfg(feature = "tunnel")]
const ACTION_STREAM_DEVICE_MOTION_STATE: &str =
    "com.apple.coredevice.action.streamdevicemotionstate";
#[cfg(feature = "tunnel")]
const ACTION_STREAM_HINGE_ANGLE: &str = "com.apple.coredevice.action.streamhingeangle";
#[cfg(feature = "tunnel")]
const ACTION_STREAM_SPATIAL_ORIENTATION: &str =
    "com.apple.coredevice.action.streamspatialorientation";
pub const FEATURE_QUERY_MOBILEGESTALT: &str = "com.apple.coredevice.feature.querymobilegestalt";
pub const FEATURE_GET_LOCKSTATE: &str = "com.apple.coredevice.feature.getlockstate";
#[cfg(feature = "tunnel")]
const HINGE_ANGLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(feature = "tunnel")]
const DEFAULT_HINGE_CHANGE_THRESHOLD_RAD: f64 = 0.01 * std::f64::consts::PI / 180.0;
#[cfg(feature = "tunnel")]
const DEFAULT_HINGE_UPDATE_INTERVAL_SEC: f64 = 0.05;

/// Parsed summary of a single display entry from `getdisplayinfo` or `displayinfoupdates`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DisplaySummary {
    pub display_id: u64,
    pub unique_id: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub rotation_degrees: u16,
    pub is_built_in: bool,
    pub active: Option<bool>,
    pub backlight_state: Option<String>,
    pub role: Option<String>,
}

/// Convert a display `currentOrientation` value (`rot0`/`rot90`/`rot180`/`rot270`) to degrees.
pub fn display_rotation_degrees(orientation: Option<&str>) -> u16 {
    match orientation.map(str::to_ascii_lowercase).as_deref() {
        Some("rot90") => 90,
        Some("rot180") => 180,
        Some("rot270") => 270,
        _ => 0,
    }
}

/// Parse all display entries in a `getdisplayinfo` / `displayinfoupdates` payload.
pub fn parse_displays(display_info: &XpcValue) -> Vec<DisplaySummary> {
    let Some(dict) = display_info.as_dict() else {
        return Vec::new();
    };
    let Some(XpcValue::Array(displays)) = dict.get("displays") else {
        return Vec::new();
    };
    displays
        .iter()
        .filter_map(XpcValue::as_dict)
        .map(parse_display_entry)
        .collect()
}

/// Pick one display out of a `getdisplayinfo` / `displayinfoupdates` payload.
///
/// Priority order:
/// 1. Explicit `display_id` match (returns a synthetic entry with that ID if absent)
/// 2. Built-in display with `active == Some(true)`
/// 3. Built-in display with `backlight_state` present and not `"off"`
/// 4. Display whose `role` matches `"primary"` (case-insensitive)
/// 5. First built-in display
/// 6. First display in list
/// 7. Synthetic fallback with `display_id: 1`
pub fn select_display(display_info: &XpcValue, display_id: Option<u64>) -> DisplaySummary {
    let displays = parse_displays(display_info);
    if let Some(target_id) = display_id {
        if let Some(found) = displays.iter().find(|d| d.display_id == target_id) {
            return found.clone();
        }
        return synthetic_display(target_id);
    }
    if let Some(found) = displays
        .iter()
        .find(|d| d.is_built_in && d.active == Some(true))
    {
        return found.clone();
    }
    if let Some(found) = displays.iter().find(|d| {
        d.is_built_in
            && d.backlight_state
                .as_deref()
                .is_some_and(|state| !state.eq_ignore_ascii_case("off"))
    }) {
        return found.clone();
    }
    if let Some(found) = displays.iter().find(|d| {
        d.role
            .as_deref()
            .is_some_and(|role| role.eq_ignore_ascii_case("primary"))
    }) {
        return found.clone();
    }
    if let Some(found) = displays.iter().find(|d| d.is_built_in) {
        return found.clone();
    }
    if let Some(first) = displays.into_iter().next() {
        return first;
    }
    synthetic_display(1)
}

/// Return whether the payload reports more than one built-in display.
pub fn is_foldable(display_info: &XpcValue) -> bool {
    parse_displays(display_info)
        .iter()
        .filter(|d| d.is_built_in)
        .count()
        > 1
}

fn synthetic_display(display_id: u64) -> DisplaySummary {
    DisplaySummary {
        display_id,
        unique_id: None,
        width: None,
        height: None,
        rotation_degrees: 0,
        is_built_in: true,
        active: None,
        backlight_state: None,
        role: None,
    }
}

fn parse_display_entry(dict: &IndexMap<String, XpcValue>) -> DisplaySummary {
    let display_id = dict
        .get("displayId")
        .and_then(xpc_value_to_u64)
        .unwrap_or(0);
    let unique_id = dict
        .get("uniqueId")
        .or_else(|| dict.get("uniqueID"))
        .and_then(XpcValue::as_str)
        .map(str::to_string);
    let (width, height) = parse_display_dimensions(dict);
    let rotation_degrees =
        display_rotation_degrees(dict.get("currentOrientation").and_then(XpcValue::as_str));
    let is_built_in = match dict.get("isBuiltIn") {
        Some(XpcValue::Bool(value)) => *value,
        _ => match dict.get("external") {
            Some(XpcValue::Bool(external)) => !*external,
            _ => match dict.get("displayType").and_then(XpcValue::as_str) {
                Some(display_type) => !display_type.eq_ignore_ascii_case("external"),
                None => true,
            },
        },
    };
    let active = match dict.get("active") {
        Some(XpcValue::Bool(value)) => Some(*value),
        _ => None,
    };
    let backlight_state = dict
        .get("backlightState")
        .and_then(XpcValue::as_str)
        .map(str::to_string);
    let role = dict
        .get("role")
        .and_then(XpcValue::as_str)
        .map(str::to_string)
        .or_else(|| match dict.get("primary") {
            Some(XpcValue::Bool(true)) => Some("primary".to_string()),
            _ => None,
        });

    DisplaySummary {
        display_id,
        unique_id,
        width,
        height,
        rotation_degrees,
        is_built_in,
        active,
        backlight_state,
        role,
    }
}

fn parse_display_dimensions(dict: &IndexMap<String, XpcValue>) -> (Option<u32>, Option<u32>) {
    if let (Some(w), Some(h)) = (xpc_u32(dict, "width"), xpc_u32(dict, "height")) {
        return (Some(w), Some(h));
    }
    for key in ["pixelSize", "nativeSize"] {
        if let Some(size) = dict.get(key).and_then(parse_size_value) {
            return (Some(size.0), Some(size.1));
        }
    }
    if let Some(XpcValue::Array(bounds)) = dict.get("bounds") {
        if let Some(size) = bounds.get(1).and_then(parse_size_value) {
            return (Some(size.0), Some(size.1));
        }
    }
    (xpc_u32(dict, "width"), xpc_u32(dict, "height"))
}

fn parse_size_value(value: &XpcValue) -> Option<(u32, u32)> {
    match value {
        XpcValue::Dictionary(dict) => {
            let w = xpc_u32(dict, "width").or_else(|| xpc_u32(dict, "Width"))?;
            let h = xpc_u32(dict, "height").or_else(|| xpc_u32(dict, "Height"))?;
            Some((w, h))
        }
        XpcValue::Array(items) if items.len() == 2 => {
            let w = xpc_value_to_u32(&items[0])?;
            let h = xpc_value_to_u32(&items[1])?;
            Some((w, h))
        }
        _ => None,
    }
}

fn xpc_u32(dict: &IndexMap<String, XpcValue>, key: &str) -> Option<u32> {
    dict.get(key).and_then(xpc_value_to_u32)
}

fn xpc_value_to_u64(value: &XpcValue) -> Option<u64> {
    match value {
        XpcValue::Uint64(v) => Some(*v),
        XpcValue::Int64(v) if *v >= 0 => Some(*v as u64),
        _ => None,
    }
}

fn xpc_value_to_u32(value: &XpcValue) -> Option<u32> {
    match value {
        XpcValue::Uint64(v) => u32::try_from(*v).ok(),
        XpcValue::Int64(v) if *v >= 0 => u32::try_from(*v).ok(),
        XpcValue::Double(v) if v.is_finite() && *v >= 0.0 && *v <= u32::MAX as f64 => {
            Some(v.round() as u32)
        }
        _ => None,
    }
}

#[derive(thiserror::Error)]
pub enum DeviceInfoError {
    #[error("xpc error: {0}")]
    Xpc(#[from] XpcError),
    #[error("protocol error: {0}")]
    Protocol(String),
}

pub struct DeviceInfoClient {
    client: XpcClient,
    device_identifier: String,
    service_features: Option<Vec<String>>,
}

impl DeviceInfoClient {
    pub fn new(client: XpcClient, device_identifier: impl Into<String>) -> Self {
        Self {
            client,
            device_identifier: device_identifier.into(),
            service_features: None,
        }
    }

    pub fn new_with_features<I, S>(
        client: XpcClient,
        device_identifier: impl Into<String>,
        service_features: I,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            client,
            device_identifier: device_identifier.into(),
            service_features: Some(service_features.into_iter().map(Into::into).collect()),
        }
    }

    fn feature_is_known_and_missing(&self, feature: &str) -> bool {
        self.service_features.as_deref().is_some_and(|features| {
            !features.is_empty() && !features.iter().any(|item| item == feature)
        })
    }

    fn ensure_feature(&self, feature: &str) -> Result<(), DeviceInfoError> {
        if self.feature_is_known_and_missing(feature) {
            return Err(DeviceInfoError::Protocol(format!(
                "CoreDevice feature {feature} is not advertised by RSD"
            )));
        }
        Ok(())
    }

    pub async fn get_device_info(&mut self) -> Result<XpcValue, DeviceInfoError> {
        self.invoke(
            FEATURE_GET_DEVICE_INFO,
            XpcValue::Dictionary(IndexMap::new()),
        )
        .await
    }

    pub async fn get_display_info(&mut self) -> Result<XpcValue, DeviceInfoError> {
        self.invoke(
            FEATURE_GET_DISPLAY_INFO,
            XpcValue::Dictionary(IndexMap::new()),
        )
        .await
    }

    pub async fn query_mobilegestalt(
        &mut self,
        keys: &[&str],
    ) -> Result<XpcValue, DeviceInfoError> {
        self.invoke(
            FEATURE_QUERY_MOBILEGESTALT,
            build_query_mobilegestalt_input(keys),
        )
        .await
    }

    pub async fn get_lockstate(&mut self) -> Result<XpcValue, DeviceInfoError> {
        self.invoke(FEATURE_GET_LOCKSTATE, XpcValue::Dictionary(IndexMap::new()))
            .await
    }

    pub async fn get_auth_listing_identifiers(&mut self) -> Result<XpcValue, DeviceInfoError> {
        self.invoke(
            FEATURE_GET_AUTH_LISTING_IDENTIFIERS,
            XpcValue::Dictionary(IndexMap::new()),
        )
        .await
    }

    pub async fn get_motion_capabilities(&mut self) -> Result<XpcValue, DeviceInfoError> {
        self.invoke(
            FEATURE_MONITOR_MOTION,
            XpcValue::Dictionary(IndexMap::new()),
        )
        .await
    }

    /// Stream `getdisplayinfo`-shaped snapshots whenever a display changes.
    #[cfg(feature = "tunnel")]
    pub fn display_info_updates(
        &mut self,
    ) -> impl futures_core::Stream<Item = Result<XpcValue, DeviceInfoError>> + '_ {
        let feature_missing = self.feature_is_known_and_missing(FEATURE_DISPLAY_INFO_UPDATES);
        async_stream::try_stream! {
            if feature_missing {
                Err(DeviceInfoError::Protocol(format!(
                    "CoreDevice feature {FEATURE_DISPLAY_INFO_UPDATES} is not advertised by RSD"
                )))?;
            }
            let mut stream = Box::pin(map_stream_errors(
                crate::services::coredevice::stream_invoke(
                    &mut self.client,
                    &self.device_identifier,
                    FEATURE_DISPLAY_INFO_UPDATES,
                    XpcValue::Dictionary(IndexMap::new()),
                ),
            ));
            while let Some(item) = stream.next().await {
                yield item?;
            }
        }
    }

    /// Stream StandBy and lock-screen visibility snapshots.
    #[cfg(feature = "tunnel")]
    pub fn standby_state_updates(
        &mut self,
    ) -> impl futures_core::Stream<Item = Result<XpcValue, DeviceInfoError>> + '_ {
        let feature_missing = self.feature_is_known_and_missing(FEATURE_STREAM_STANDBY_STATE);
        async_stream::try_stream! {
            if feature_missing {
                Err(DeviceInfoError::Protocol(format!(
                    "CoreDevice feature {FEATURE_STREAM_STANDBY_STATE} is not advertised by RSD"
                )))?;
            }
            let mut stream = Box::pin(map_stream_errors(
                crate::services::coredevice::stream_invoke(
                    &mut self.client,
                    &self.device_identifier,
                    FEATURE_STREAM_STANDBY_STATE,
                    XpcValue::Dictionary(IndexMap::new()),
                ),
            ));
            while let Some(item) = stream.next().await {
                yield item?;
            }
        }
    }

    /// Stream CoreMotion device motion state snapshots.
    #[cfg(feature = "tunnel")]
    pub fn device_motion_state_updates(
        &mut self,
    ) -> impl futures_core::Stream<Item = Result<XpcValue, DeviceInfoError>> + '_ {
        let feature_missing = self.feature_is_known_and_missing(FEATURE_MONITOR_MOTION);
        async_stream::try_stream! {
            if feature_missing {
                Err(DeviceInfoError::Protocol(format!(
                    "CoreDevice feature {FEATURE_MONITOR_MOTION} is not advertised by RSD"
                )))?;
            }
            let mut stream = Box::pin(map_stream_errors(
                crate::services::coredevice::stream_invoke_with_action(
                    &mut self.client,
                    &self.device_identifier,
                    FEATURE_MONITOR_MOTION,
                    Some(ACTION_STREAM_DEVICE_MOTION_STATE),
                    XpcValue::Dictionary(IndexMap::new()),
                ),
            ));
            while let Some(item) = stream.next().await {
                yield item?;
            }
        }
    }

    /// Stream foldable hinge angle updates.
    ///
    /// `change_threshold_rad` is converted to degrees for the Swift
    /// `Measurement<UnitAngle>` wire payload.
    #[cfg(feature = "tunnel")]
    pub fn hinge_angle_updates(
        &mut self,
        change_threshold_rad: f64,
        update_interval_sec: f64,
    ) -> impl futures_core::Stream<Item = Result<XpcValue, DeviceInfoError>> + '_ {
        let feature_missing = self.feature_is_known_and_missing(FEATURE_MONITOR_MOTION);
        async_stream::try_stream! {
            if feature_missing {
                Err(DeviceInfoError::Protocol(format!(
                    "CoreDevice feature {FEATURE_MONITOR_MOTION} is not advertised by RSD"
                )))?;
            }
            let mut stream = Box::pin(map_stream_errors(
                crate::services::coredevice::stream_invoke_with_action(
                    &mut self.client,
                    &self.device_identifier,
                    FEATURE_MONITOR_MOTION,
                    Some(ACTION_STREAM_HINGE_ANGLE),
                    build_motion_stream_input(change_threshold_rad, update_interval_sec),
                ),
            ));
            while let Some(item) = stream.next().await {
                yield item?;
            }
        }
    }

    /// Stream spatial orientation attitude updates.
    ///
    /// `change_threshold_rad` is converted to degrees for the Swift
    /// `Measurement<UnitAngle>` wire payload.
    #[cfg(feature = "tunnel")]
    pub fn spatial_orientation_updates(
        &mut self,
        change_threshold_rad: f64,
        update_interval_sec: f64,
    ) -> impl futures_core::Stream<Item = Result<XpcValue, DeviceInfoError>> + '_ {
        let feature_missing = self.feature_is_known_and_missing(FEATURE_MONITOR_MOTION);
        async_stream::try_stream! {
            if feature_missing {
                Err(DeviceInfoError::Protocol(format!(
                    "CoreDevice feature {FEATURE_MONITOR_MOTION} is not advertised by RSD"
                )))?;
            }
            let mut stream = Box::pin(map_stream_errors(
                crate::services::coredevice::stream_invoke_with_action(
                    &mut self.client,
                    &self.device_identifier,
                    FEATURE_MONITOR_MOTION,
                    Some(ACTION_STREAM_SPATIAL_ORIENTATION),
                    build_motion_stream_input(change_threshold_rad, update_interval_sec),
                ),
            ));
            while let Some(item) = stream.next().await {
                yield item?;
            }
        }
    }

    /// Read the first valid hinge angle sample within 5 seconds and return it
    /// in degrees clamped to `0.0..=180.0`.
    ///
    /// Consumes `self` so the dedicated side-channel connection is closed once
    /// the sample has been read.
    #[cfg(feature = "tunnel")]
    pub async fn get_hinge_angle_degrees(mut self) -> Result<f64, DeviceInfoError> {
        let sample = tokio::time::timeout(HINGE_ANGLE_TIMEOUT, async {
            let mut stream = Box::pin(self.hinge_angle_updates(
                DEFAULT_HINGE_CHANGE_THRESHOLD_RAD,
                DEFAULT_HINGE_UPDATE_INTERVAL_SEC,
            ));
            match stream.next().await {
                Some(item) => item,
                None => Err(DeviceInfoError::Protocol(
                    "hinge angle stream ended before reporting a sample".to_string(),
                )),
            }
        })
        .await
        .map_err(|_| {
            DeviceInfoError::Protocol(format!(
                "the device did not report its hinge within {}s",
                HINGE_ANGLE_TIMEOUT.as_secs()
            ))
        })??;
        parse_hinge_angle_degrees(&sample)
    }

    pub async fn invoke(
        &mut self,
        feature_identifier: &str,
        input: XpcValue,
    ) -> Result<XpcValue, DeviceInfoError> {
        self.ensure_feature(feature_identifier)?;
        let response = self
            .client
            .call_any_stream(build_request(
                &self.device_identifier,
                feature_identifier,
                input,
            ))
            .await?;
        crate::services::coredevice::parse_output(response).map_err(DeviceInfoError::Protocol)
    }
}

fn build_query_mobilegestalt_input(keys: &[&str]) -> XpcValue {
    XpcValue::Dictionary(IndexMap::from([(
        "keys".to_string(),
        XpcValue::Array(
            keys.iter()
                .map(|key| XpcValue::String((*key).to_string()))
                .collect(),
        ),
    )]))
}

fn build_request(device_identifier: &str, feature_identifier: &str, input: XpcValue) -> XpcValue {
    crate::services::coredevice::build_request(device_identifier, feature_identifier, input)
}

#[cfg(feature = "tunnel")]
fn map_stream_errors<'a>(
    stream: impl futures_core::Stream<Item = Result<XpcValue, XpcError>> + 'a,
) -> impl futures_core::Stream<Item = Result<XpcValue, DeviceInfoError>> + 'a {
    async_stream::try_stream! {
        let mut stream = Box::pin(stream);
        while let Some(item) = stream.next().await {
            yield item?;
        }
    }
}

#[cfg(feature = "tunnel")]
fn build_angle_measurement(radians: f64) -> XpcValue {
    let degrees = if radians.is_finite() && radians >= 0.0 {
        radians.to_degrees()
    } else {
        0.0
    };
    XpcValue::Dictionary(IndexMap::from([
        ("value".to_string(), XpcValue::Double(degrees)),
        (
            "unit".to_string(),
            XpcValue::Dictionary(IndexMap::from([
                ("symbol".to_string(), XpcValue::String("°".to_string())),
                (
                    "converter".to_string(),
                    XpcValue::Dictionary(IndexMap::from([
                        (
                            "coefficient".to_string(),
                            XpcValue::Double(std::f64::consts::PI / 180.0),
                        ),
                        ("constant".to_string(), XpcValue::Double(0.0)),
                    ])),
                ),
            ])),
        ),
    ]))
}

#[cfg(feature = "tunnel")]
fn build_duration(seconds: f64) -> XpcValue {
    let clamped = if seconds.is_finite() && seconds > 0.0 {
        seconds
    } else {
        0.0
    };
    let scaled = (clamped * 1e18_f64).round();
    let attoseconds: i128 = if scaled >= (i128::MAX as f64) {
        i128::MAX
    } else {
        scaled as i128
    };
    let high = (attoseconds >> 64) as i64;
    let low = attoseconds as u64;
    XpcValue::Array(vec![XpcValue::Int64(high), XpcValue::Uint64(low)])
}

#[cfg(feature = "tunnel")]
fn build_motion_stream_input(change_threshold_rad: f64, update_interval_sec: f64) -> XpcValue {
    XpcValue::Dictionary(IndexMap::from([
        (
            "changeThreshold".to_string(),
            build_angle_measurement(change_threshold_rad),
        ),
        (
            "updateInterval".to_string(),
            build_duration(update_interval_sec),
        ),
    ]))
}

#[cfg(feature = "tunnel")]
fn parse_hinge_angle_degrees(sample: &XpcValue) -> Result<f64, DeviceInfoError> {
    let dict = sample.as_dict().ok_or_else(|| {
        DeviceInfoError::Protocol("hinge angle update is not a dictionary".to_string())
    })?;
    if !matches!(dict.get("isAngleValid"), Some(XpcValue::Bool(true))) {
        return Err(DeviceInfoError::Protocol(
            "the device reports no valid hinge angle".to_string(),
        ));
    }
    let measurement = dict
        .get("mechanicalAngle")
        .or_else(|| dict.get("angle"))
        .and_then(XpcValue::as_dict)
        .ok_or_else(|| {
            DeviceInfoError::Protocol("hinge angle update is missing mechanicalAngle".to_string())
        })?;
    let raw_value = match measurement.get("value") {
        Some(XpcValue::Double(v)) => *v,
        Some(XpcValue::Int64(v)) => *v as f64,
        Some(XpcValue::Uint64(v)) => *v as f64,
        _ => {
            return Err(DeviceInfoError::Protocol(
                "hinge angle measurement is missing numeric value".to_string(),
            ));
        }
    };
    if !raw_value.is_finite() {
        return Err(DeviceInfoError::Protocol(
            "hinge angle measurement value is not finite".to_string(),
        ));
    }
    let unit_symbol = measurement
        .get("unit")
        .and_then(XpcValue::as_dict)
        .and_then(|unit| unit.get("symbol"))
        .and_then(XpcValue::as_str);
    let degrees = match unit_symbol {
        Some(symbol)
            if symbol.eq_ignore_ascii_case("rad") || symbol.eq_ignore_ascii_case("radians") =>
        {
            raw_value.to_degrees()
        }
        _ => raw_value,
    };
    Ok(degrees.clamp(0.0, 180.0))
}

pub fn xpc_value_to_plist(value: &XpcValue) -> plist::Value {
    match value {
        XpcValue::Null => plist::Value::String("null".into()),
        XpcValue::Bool(value) => plist::Value::Boolean(*value),
        XpcValue::Int64(value) => plist::Value::Integer((*value).into()),
        XpcValue::Uint64(value) => plist::Value::Integer((*value).into()),
        XpcValue::Double(value) => plist::Value::Real(*value),
        XpcValue::Date(value) => plist::Value::Integer((*value).into()),
        XpcValue::Data(bytes) => plist::Value::Data(bytes.to_vec()),
        XpcValue::String(value) => plist::Value::String(value.clone()),
        XpcValue::Uuid(bytes) => plist::Value::String(uuid::Uuid::from_bytes(*bytes).to_string()),
        XpcValue::Array(values) => {
            plist::Value::Array(values.iter().map(xpc_value_to_plist).collect())
        }
        XpcValue::Dictionary(values) => plist::Value::Dictionary(
            values
                .iter()
                .map(|(key, value)| (key.clone(), xpc_value_to_plist(value)))
                .collect(),
        ),
        XpcValue::FileTransfer { msg_id, data } => {
            plist::Value::Dictionary(plist::Dictionary::from_iter([
                (
                    "msg_id".to_string(),
                    plist::Value::Integer((*msg_id).into()),
                ),
                ("data".to_string(), xpc_value_to_plist(data)),
            ]))
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::xpc::{XpcMessage, XpcValue};

    use super::*;

    #[test]
    fn build_query_mobilegestalt_request_uses_coredevice_envelope() {
        let request = build_request(
            "DEVICE-ID",
            FEATURE_QUERY_MOBILEGESTALT,
            build_query_mobilegestalt_input(&["ProductVersion", "MainScreenCanvasSizes"]),
        );
        let dict = request.as_dict().expect("request should be a dictionary");

        assert_eq!(
            dict["CoreDevice.featureIdentifier"].as_str(),
            Some(FEATURE_QUERY_MOBILEGESTALT)
        );
        let device_identifier = dict["CoreDevice.deviceIdentifier"]
            .as_str()
            .expect("modern device identifier should be a string");
        assert!(uuid::Uuid::parse_str(device_identifier).is_ok());
        assert_eq!(
            dict["CoreDevice.CoreDeviceDDIProtocolVersion"],
            XpcValue::Int64(2)
        );

        let input = dict["CoreDevice.input"]
            .as_dict()
            .expect("CoreDevice.input should be a dictionary");
        assert_eq!(
            input["keys"],
            XpcValue::Array(vec![
                XpcValue::String("ProductVersion".into()),
                XpcValue::String("MainScreenCanvasSizes".into()),
            ])
        );
    }

    #[test]
    fn coredevice_output_extracts_success_payload() {
        let response = XpcMessage {
            flags: 0,
            msg_id: 1,
            body: Some(XpcValue::Dictionary(IndexMap::from([(
                "CoreDevice.output".to_string(),
                XpcValue::Dictionary(IndexMap::from([(
                    "ProductVersion".to_string(),
                    XpcValue::String("17.4".into()),
                )])),
            )]))),
        };

        let output =
            crate::services::coredevice::parse_output(response).expect("output should parse");
        let dict = output.as_dict().expect("output should be a dictionary");
        assert_eq!(dict["ProductVersion"].as_str(), Some("17.4"));
    }

    #[test]
    fn coredevice_output_reports_error_payload() {
        let response = XpcMessage {
            flags: 0,
            msg_id: 1,
            body: Some(XpcValue::Dictionary(IndexMap::from([(
                "CoreDevice.error".to_string(),
                XpcValue::Dictionary(IndexMap::from([(
                    "localizedDescription".to_string(),
                    XpcValue::String("denied".into()),
                )])),
            )]))),
        };

        let err = crate::services::coredevice::parse_output(response)
            .expect_err("errors should be surfaced");
        assert!(err.to_string().contains("denied"));
    }

    #[test]
    fn xpc_value_to_plist_preserves_mobilegestalt_dictionary_shape() {
        let value = XpcValue::Dictionary(IndexMap::from([
            (
                "ProductVersion".to_string(),
                XpcValue::String("17.4".into()),
            ),
            (
                "MainScreenCanvasSizes".to_string(),
                XpcValue::Array(vec![XpcValue::Dictionary(IndexMap::from([(
                    "Width".to_string(),
                    XpcValue::Uint64(1290),
                )]))]),
            ),
        ]));

        let plist = xpc_value_to_plist(&value);
        let dict = plist
            .as_dictionary()
            .expect("converted mobilegestalt should be a dictionary");
        assert_eq!(
            dict.get("ProductVersion").and_then(plist::Value::as_string),
            Some("17.4")
        );
        assert!(dict
            .get("MainScreenCanvasSizes")
            .and_then(plist::Value::as_array)
            .is_some());
    }

    fn duo_displays(open: bool) -> XpcValue {
        let make =
            |id: u64, unique: &str, w: f64, h: f64, active: bool, primary: bool, orient: &str| {
                let backlight = if active { "activeOn" } else { "off" };
                XpcValue::Dictionary(IndexMap::from([
                    ("displayId".to_string(), XpcValue::Uint64(id)),
                    ("uniqueId".to_string(), XpcValue::String(unique.to_string())),
                    ("external".to_string(), XpcValue::Bool(false)),
                    ("active".to_string(), XpcValue::Bool(active)),
                    ("primary".to_string(), XpcValue::Bool(primary)),
                    (
                        "backlightState".to_string(),
                        XpcValue::String(backlight.to_string()),
                    ),
                    (
                        "currentOrientation".to_string(),
                        XpcValue::String(orient.to_string()),
                    ),
                    (
                        "bounds".to_string(),
                        XpcValue::Array(vec![
                            XpcValue::Array(vec![XpcValue::Double(0.0), XpcValue::Double(0.0)]),
                            XpcValue::Array(vec![XpcValue::Double(w), XpcValue::Double(h)]),
                        ]),
                    ),
                ]))
            };
        XpcValue::Dictionary(IndexMap::from([(
            "displays".to_string(),
            XpcValue::Array(vec![
                make(1, "cover-uuid", 1398.0, 2034.0, !open, true, "rot0"),
                make(2, "inner-uuid", 2853.0, 2007.0, open, false, "rot90"),
            ]),
        )]))
    }

    #[test]
    fn display_rotation_degrees_handles_case_and_unknown_values() {
        assert_eq!(display_rotation_degrees(Some("rot0")), 0);
        assert_eq!(display_rotation_degrees(Some("ROT90")), 90);
        assert_eq!(display_rotation_degrees(Some("rot180")), 180);
        assert_eq!(display_rotation_degrees(Some("Rot270")), 270);
        assert_eq!(display_rotation_degrees(Some("unknown")), 0);
        assert_eq!(display_rotation_degrees(None), 0);
    }

    #[test]
    fn parse_and_select_displays_follow_priority_order() {
        let open = duo_displays(true);
        assert!(is_foldable(&open));
        let selected = select_display(&open, None);
        assert_eq!(selected.display_id, 2);
        assert_eq!(selected.unique_id.as_deref(), Some("inner-uuid"));
        assert_eq!(selected.width, Some(2853));
        assert_eq!(selected.height, Some(2007));
        assert_eq!(selected.rotation_degrees, 90);
        assert!(selected.is_built_in);
        assert_eq!(selected.active, Some(true));
        assert_eq!(selected.backlight_state.as_deref(), Some("activeOn"));
        assert_eq!(selected.role, None);

        let explicit = select_display(&open, Some(1));
        assert_eq!(explicit.display_id, 1);
        assert_eq!(explicit.unique_id.as_deref(), Some("cover-uuid"));
        assert_eq!(explicit.role.as_deref(), Some("primary"));

        let missing_explicit = select_display(&open, Some(99));
        assert_eq!(missing_explicit.display_id, 99);
        assert_eq!(missing_explicit.unique_id, None);

        let backlight_only = XpcValue::Dictionary(IndexMap::from([(
            "displays".to_string(),
            XpcValue::Array(vec![
                XpcValue::Dictionary(IndexMap::from([
                    ("displayId".to_string(), XpcValue::Int64(1)),
                    ("isBuiltIn".to_string(), XpcValue::Bool(true)),
                    ("backlightState".to_string(), XpcValue::String("off".into())),
                    ("role".to_string(), XpcValue::String("PRIMARY".into())),
                ])),
                XpcValue::Dictionary(IndexMap::from([
                    ("displayId".to_string(), XpcValue::Int64(2)),
                    (
                        "displayType".to_string(),
                        XpcValue::String("internal".into()),
                    ),
                    (
                        "backlightState".to_string(),
                        XpcValue::String("activeOn".into()),
                    ),
                    (
                        "pixelSize".to_string(),
                        XpcValue::Dictionary(IndexMap::from([
                            ("width".to_string(), XpcValue::Uint64(1200)),
                            ("height".to_string(), XpcValue::Uint64(2400)),
                        ])),
                    ),
                ])),
            ]),
        )]));
        let lit = select_display(&backlight_only, None);
        assert_eq!(lit.display_id, 2);
        assert_eq!(lit.width, Some(1200));
        assert_eq!(lit.height, Some(2400));

        let primary_fallback = XpcValue::Dictionary(IndexMap::from([(
            "displays".to_string(),
            XpcValue::Array(vec![
                XpcValue::Dictionary(IndexMap::from([
                    ("displayId".to_string(), XpcValue::Uint64(5)),
                    (
                        "displayType".to_string(),
                        XpcValue::String("external".into()),
                    ),
                    (
                        "nativeSize".to_string(),
                        XpcValue::Array(vec![XpcValue::Uint64(1920), XpcValue::Uint64(1080)]),
                    ),
                ])),
                XpcValue::Dictionary(IndexMap::from([
                    ("displayId".to_string(), XpcValue::Uint64(3)),
                    ("isBuiltIn".to_string(), XpcValue::Bool(true)),
                    ("role".to_string(), XpcValue::String("primary".into())),
                ])),
            ]),
        )]));
        assert!(!is_foldable(&primary_fallback));
        assert_eq!(select_display(&primary_fallback, None).display_id, 3);

        let built_in_fallback = XpcValue::Dictionary(IndexMap::from([(
            "displays".to_string(),
            XpcValue::Array(vec![
                XpcValue::Dictionary(IndexMap::from([
                    ("displayId".to_string(), XpcValue::Uint64(5)),
                    ("external".to_string(), XpcValue::Bool(true)),
                ])),
                XpcValue::Dictionary(IndexMap::from([
                    ("displayId".to_string(), XpcValue::Uint64(4)),
                    ("external".to_string(), XpcValue::Bool(false)),
                ])),
            ]),
        )]));
        assert_eq!(select_display(&built_in_fallback, None).display_id, 4);

        let external_only = XpcValue::Dictionary(IndexMap::from([(
            "displays".to_string(),
            XpcValue::Array(vec![XpcValue::Dictionary(IndexMap::from([
                ("displayId".to_string(), XpcValue::Uint64(7)),
                ("external".to_string(), XpcValue::Bool(true)),
            ]))]),
        )]));
        assert_eq!(select_display(&external_only, None).display_id, 7);

        let empty = XpcValue::Dictionary(IndexMap::new());
        assert!(!is_foldable(&empty));
        assert_eq!(select_display(&empty, None), synthetic_display(1));
    }

    #[cfg(feature = "tunnel")]
    #[test]
    fn duration_and_angle_measurement_match_upstream_wire_shape() {
        let half_sec = build_duration(0.5);
        assert_eq!(
            half_sec,
            XpcValue::Array(vec![
                XpcValue::Int64(0),
                XpcValue::Uint64(500_000_000_000_000_000),
            ])
        );
        let hundred_sec = build_duration(100.0);
        let XpcValue::Array(parts) = hundred_sec else {
            panic!("duration should be an array");
        };
        let (XpcValue::Int64(high), XpcValue::Uint64(low)) = (&parts[0], &parts[1]) else {
            panic!("duration parts must be Int64 and Uint64");
        };
        assert_eq!(
            ((*high as i128) << 64) + (*low as i128),
            100_000_000_000_000_000_000
        );

        let measurement = build_angle_measurement(2.0_f64.to_radians());
        let dict = measurement.as_dict().unwrap();
        let XpcValue::Double(val) = dict["value"] else {
            panic!("angle value must be Double");
        };
        assert!((val - 2.0).abs() < 1e-12);
        let unit = dict["unit"].as_dict().unwrap();
        assert_eq!(unit["symbol"].as_str(), Some("°"));
        let XpcValue::Double(coeff) = unit["converter"].as_dict().unwrap()["coefficient"] else {
            panic!("converter coefficient must be Double");
        };
        assert!((coeff - std::f64::consts::PI / 180.0).abs() < 1e-12);
    }

    #[cfg(feature = "tunnel")]
    #[test]
    fn parse_hinge_angle_degrees_validates_converts_and_clamps() {
        let deg_sample = XpcValue::Dictionary(IndexMap::from([
            ("isAngleValid".to_string(), XpcValue::Bool(true)),
            (
                "mechanicalAngle".to_string(),
                XpcValue::Dictionary(IndexMap::from([
                    ("value".to_string(), XpcValue::Double(89.44)),
                    (
                        "unit".to_string(),
                        XpcValue::Dictionary(IndexMap::from([(
                            "symbol".to_string(),
                            XpcValue::String("°".into()),
                        )])),
                    ),
                ])),
            ),
            (
                "angle".to_string(),
                XpcValue::Dictionary(IndexMap::from([(
                    "value".to_string(),
                    XpcValue::Double(90.97),
                )])),
            ),
        ]));
        assert_eq!(parse_hinge_angle_degrees(&deg_sample).unwrap(), 89.44);

        let rad_sample = XpcValue::Dictionary(IndexMap::from([
            ("isAngleValid".to_string(), XpcValue::Bool(true)),
            (
                "mechanicalAngle".to_string(),
                XpcValue::Dictionary(IndexMap::from([
                    (
                        "value".to_string(),
                        XpcValue::Double(std::f64::consts::FRAC_PI_2),
                    ),
                    (
                        "unit".to_string(),
                        XpcValue::Dictionary(IndexMap::from([(
                            "symbol".to_string(),
                            XpcValue::String("rad".into()),
                        )])),
                    ),
                ])),
            ),
        ]));
        assert!((parse_hinge_angle_degrees(&rad_sample).unwrap() - 90.0).abs() < 1e-9);

        let clamped_low = XpcValue::Dictionary(IndexMap::from([
            ("isAngleValid".to_string(), XpcValue::Bool(true)),
            (
                "mechanicalAngle".to_string(),
                XpcValue::Dictionary(IndexMap::from([(
                    "value".to_string(),
                    XpcValue::Double(-2.5),
                )])),
            ),
        ]));
        assert_eq!(parse_hinge_angle_degrees(&clamped_low).unwrap(), 0.0);

        let clamped_high = XpcValue::Dictionary(IndexMap::from([
            ("isAngleValid".to_string(), XpcValue::Bool(true)),
            (
                "mechanicalAngle".to_string(),
                XpcValue::Dictionary(IndexMap::from([(
                    "value".to_string(),
                    XpcValue::Double(190.0),
                )])),
            ),
        ]));
        assert_eq!(parse_hinge_angle_degrees(&clamped_high).unwrap(), 180.0);

        let invalid = XpcValue::Dictionary(IndexMap::from([
            ("isAngleValid".to_string(), XpcValue::Bool(false)),
            (
                "mechanicalAngle".to_string(),
                XpcValue::Dictionary(IndexMap::from([(
                    "value".to_string(),
                    XpcValue::Double(45.0),
                )])),
            ),
        ]));
        assert!(parse_hinge_angle_degrees(&invalid).is_err());
    }

    #[cfg(feature = "tunnel")]
    fn test_h2_frame(frame_type: u8, flags: u8, stream_id: u32, payload: &[u8]) -> Vec<u8> {
        let len = payload.len();
        let mut out = Vec::with_capacity(9 + len);
        out.push(((len >> 16) & 0xFF) as u8);
        out.push(((len >> 8) & 0xFF) as u8);
        out.push((len & 0xFF) as u8);
        out.push(frame_type);
        out.push(flags);
        out.extend_from_slice(&(stream_id & 0x7FFF_FFFF).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[cfg(feature = "tunnel")]
    async fn read_test_h2_frame(peer: &mut tokio::io::DuplexStream) -> (u8, u32, Vec<u8>) {
        use tokio::io::AsyncReadExt;
        let mut header = [0u8; 9];
        peer.read_exact(&mut header).await.unwrap();
        let size = ((header[0] as usize) << 16) | ((header[1] as usize) << 8) | header[2] as usize;
        let mut body = vec![0u8; size];
        peer.read_exact(&mut body).await.unwrap();
        (
            header[3],
            u32::from_be_bytes(header[5..9].try_into().unwrap()),
            body,
        )
    }

    #[cfg(feature = "tunnel")]
    async fn test_xpc_client() -> (XpcClient, tokio::io::DuplexStream) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (stream, mut peer) = tokio::io::duplex(4096);
        let (client, ()) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(XpcClient::connect_stream(stream), async {
                let mut preface = [0u8; 58];
                peer.read_exact(&mut preface).await.unwrap();
                assert_eq!(&preface[..24], crate::xpc::h2_raw::H2_PREFACE);
                peer.write_all(&test_h2_frame(0x04, 0, 0, &[]))
                    .await
                    .unwrap();
                assert_eq!(read_test_h2_frame(&mut peer).await.0, 0x04);
                let empty = crate::xpc::message::encode_message(&XpcMessage {
                    flags: crate::xpc::message::flags::ALWAYS_SET,
                    msg_id: 0,
                    body: None,
                })
                .unwrap();
                for (index, stream_id) in [1u32, 1, 3].into_iter().enumerate() {
                    if index < 2 {
                        let (frame_type, id, _) = read_test_h2_frame(&mut peer).await;
                        assert_eq!((frame_type, id), (0x01, if index == 0 { 1 } else { 3 }));
                    }
                    let (frame_type, id, _) = read_test_h2_frame(&mut peer).await;
                    assert_eq!((frame_type, id), (0x00, stream_id));
                    peer.write_all(&test_h2_frame(0x00, 0, stream_id, &empty))
                        .await
                        .unwrap();
                }
            })
        })
        .await
        .unwrap();
        (client.unwrap(), peer)
    }

    #[cfg(feature = "tunnel")]
    #[tokio::test]
    async fn invoke_accepts_reply_on_client_server_stream() {
        use tokio::io::AsyncWriteExt;
        let (xpc, mut peer) = test_xpc_client().await;
        let mut client = DeviceInfoClient::new_with_features(xpc, "udid", [FEATURE_GET_LOCKSTATE]);
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(client.get_lockstate(), async {
                let (frame_type, stream_id, raw) = read_test_h2_frame(&mut peer).await;
                assert_eq!((frame_type, stream_id), (0x00, 1));
                let request = crate::xpc::message::decode_message(raw.into()).unwrap();
                let reply = crate::xpc::message::encode_message(&XpcMessage {
                    flags: crate::xpc::message::flags::ALWAYS_SET
                        | crate::xpc::message::flags::DATA
                        | crate::xpc::message::flags::REPLY,
                    msg_id: request.msg_id,
                    body: Some(XpcValue::Dictionary(IndexMap::from([(
                        "CoreDevice.output".to_string(),
                        XpcValue::Dictionary(IndexMap::from([(
                            "passcodeLocked".to_string(),
                            XpcValue::Bool(false),
                        )])),
                    )]))),
                })
                .unwrap();
                // Reply on stream 1 (clientServer) rather than stream 3.
                peer.write_all(&test_h2_frame(0x00, 0, 1, &reply))
                    .await
                    .unwrap();
            })
        })
        .await
        .unwrap();
        let output = result.expect("stream-1 reply should be accepted");
        assert_eq!(
            output.as_dict().and_then(|d| d.get("passcodeLocked")),
            Some(&XpcValue::Bool(false))
        );
    }

    #[cfg(feature = "tunnel")]
    #[tokio::test]
    async fn new_with_features_rejects_unadvertised_feature_without_sending() {
        use tokio::io::AsyncReadExt;
        let (xpc, mut peer) = test_xpc_client().await;
        let mut client =
            DeviceInfoClient::new_with_features(xpc, "udid", [FEATURE_GET_DEVICE_INFO]);

        let invoke_err = client
            .get_display_info()
            .await
            .expect_err("unadvertised feature should fail before sending");
        assert!(matches!(
            invoke_err,
            DeviceInfoError::Protocol(ref msg) if msg.contains(FEATURE_GET_DISPLAY_INFO)
        ));

        let mut display_stream = Box::pin(client.display_info_updates());
        let display_err = display_stream
            .next()
            .await
            .expect("stream should yield an error")
            .expect_err("unadvertised display stream should fail before sending");
        assert!(matches!(
            display_err,
            DeviceInfoError::Protocol(ref msg) if msg.contains(FEATURE_DISPLAY_INFO_UPDATES)
        ));
        drop(display_stream);

        let mut standby_stream = Box::pin(client.standby_state_updates());
        let standby_err = standby_stream
            .next()
            .await
            .expect("stream should yield an error")
            .expect_err("unadvertised standby stream should fail before sending");
        assert!(matches!(
            standby_err,
            DeviceInfoError::Protocol(ref msg) if msg.contains(FEATURE_STREAM_STANDBY_STATE)
        ));
        drop(standby_stream);

        let mut motion_stream = Box::pin(client.device_motion_state_updates());
        let motion_err = motion_stream
            .next()
            .await
            .expect("stream should yield an error")
            .expect_err("unadvertised motion stream should fail before sending");
        assert!(matches!(
            motion_err,
            DeviceInfoError::Protocol(ref msg) if msg.contains(FEATURE_MONITOR_MOTION)
        ));
        drop(motion_stream);

        // No wire request should have been written to the peer.
        let mut buf = [0u8; 16];
        let read_res =
            tokio::time::timeout(std::time::Duration::from_millis(50), peer.read(&mut buf)).await;
        assert!(read_res.is_err(), "unexpected bytes sent to peer");

        // An empty advertised feature list remains permissive for older transports.
        let (xpc_empty, mut peer_empty) = test_xpc_client().await;
        let mut permissive =
            DeviceInfoClient::new_with_features(xpc_empty, "udid", Vec::<String>::new());
        assert!(!permissive.feature_is_known_and_missing(FEATURE_GET_DISPLAY_INFO));
        let (sent, ()) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            let fut = permissive.get_display_info();
            tokio::pin!(fut);
            let mut got_frame = false;
            tokio::select! {
                _ = &mut fut => {}
                res = read_test_h2_frame(&mut peer_empty) => {
                    assert_eq!((res.0, res.1), (0x00, 1));
                    got_frame = true;
                }
            }
            (got_frame, ())
        })
        .await
        .unwrap();
        assert!(sent, "empty feature list should permit sending request");
    }
}
