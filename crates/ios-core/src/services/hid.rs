//! CoreDevice HID input over RemoteXPC.
//!
//! The wire format in this module follows pymobiledevice3's
//! `remote/core_device/hid_service.py`.  In particular, touchscreen reports
//! are the 58-byte single-contact report used by the universal HID service;
//! they do not contain a contact-id or pressure field.  The public state
//! machine therefore rejects concurrent contacts instead of silently putting
//! fields on the wire that CoreDevice does not understand.

crate::redaction::error_debug!(HidError);

use std::fmt;
use std::str::FromStr;
use std::time::{Duration, Instant};

use bytes::Bytes;
use indexmap::IndexMap;

use crate::device::ResolvedServiceMetadata;
use crate::services::display::MediaStreamSession;
use crate::xpc::{XpcClient, XpcError, XpcMessage, XpcValue};

pub use crate::services::coredevice::CoreDeviceEnvelopeMode;

/// RSD service hosting Indigo button events.
pub const INDIGO_SERVICE_NAME: &str = "com.apple.coredevice.hid.indigo";
/// RSD service hosting universal HID reports.
pub const UNIVERSAL_SERVICE_NAME: &str = "com.apple.coredevice.hid.universalhidservice";
/// Feature used by Indigo button events.
pub const BUTTON_FEATURE: &str = "com.apple.coredevice.feature.remote.hid.button";
/// Feature used by Indigo digitizer (touch and edge-swipe) events.
pub const DIGITIZER_FEATURE: &str = "com.apple.coredevice.feature.remote.hid.digitizer";
/// Feature used by Indigo vendor-defined virtualization events.
pub const VENDOR_DEFINED_FEATURE: &str = "com.apple.coredevice.feature.remote.hid.vendordefined";
/// Feature used by universal HID reports and virtual services.
pub const UNIVERSAL_FEATURE: &str = "com.apple.coredevice.feature.remote.universalhidservice";

const BUTTON_MESSAGE_TYPE: &str = "IndigoButtonEvent";
const DIGITIZER_MESSAGE_TYPE: &str = "IndigoDigitizerEvent";
const VENDOR_DEFINED_MESSAGE_TYPE: &str = "IndigoVendorDefinedEvent";
const UNIVERSAL_MESSAGE_TYPE: &str = "Request";
const SIDE_CHANNEL_REPORT_LIMIT: usize = 4 * 1024;
/// HID usage `(usage_page, usage_code)` for the Action button.
pub const BUTTON_ACTION_USAGE: (u64, u64) = (0x0b, 0x2d);
/// HID usage `(usage_page, usage_code)` for the Camera Control button.
pub const BUTTON_CAMERA_CONTROL_USAGE: (u64, u64) = (0xff00, 0x66);
/// HID usage `(usage_page, usage_code)` for the stateful ring/silent switch.
pub const MUTE_SWITCH_USAGE: (u64, u64) = (0x0b, 0x2e);
/// Universal HID `_ServiceID` hosting Apple Virtualization controls.
pub const VIRTUALIZATION_SERVICE_ID: u64 = 0x500;
/// Vendor-defined HID usage page for Apple Virtualization controls.
pub const VIRTUALIZATION_USAGE_PAGE: u64 = 0xff61;
/// Vendor-defined HID usage code for Apple Virtualization controls.
pub const VIRTUALIZATION_USAGE: u64 = 0x5b;
/// Grace period kept after sending the unstick report to
/// [`VIRTUALIZATION_SERVICE_ID`] before closing the Universal HID connection.
pub const VIRTUALIZATION_CLOSE_GRACE: Duration = Duration::from_millis(250);
/// Empty virtualization report sent to [`VIRTUALIZATION_SERVICE_ID`] to unstick
/// a foldable's orientation picker after a reboot.
pub const EMPTY_VIRTUALIZATION_REPORT: [u8; 6] = [0x81, 0x61, 0xff, 0x5b, 0x00, 0x00];
/// Closed foldable hinge angle in degrees.
pub const HINGE_CLOSED_DEGREES: f64 = 0.0;
/// Half-open foldable hinge angle in degrees.
pub const HINGE_HALF_OPEN_DEGREES: f64 = 130.0;
/// Fully open flat foldable hinge angle in degrees.
pub const HINGE_OPEN_FLAT_DEGREES: f64 = 180.0;
const VIRTUALIZATION_PROVIDER: &str = "com.apple.Virtualization.VirtualMachines";
const HINGE_CONTROL: &str = "hinge-slider-control";
const ORIENTATION_CONTROL: &str = "orientation-picker-control";
const VIRTUALIZATION_HEADER: [u8; 8] = [0xd3, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x81];
const VIRTUALIZATION_KEY: u8 = 0x08;
const VIRTUALIZATION_STRING: u8 = 0x09;
const VIRTUALIZATION_DOUBLE: u8 = 0x04;
const VIRTUALIZATION_LAST: u8 = 0x80;
const VIRTUALIZATION_DOUBLE_HEADER: u8 = 0x3f;
const COVER_DISPLAY_MAX_ANGLE: f64 = 90.0;
const INNER_DISPLAY_MIN_ANGLE: f64 = 130.0;
/// HID reports are deliberately rate limited.  This is a protocol guard, not
/// a timing guarantee: callers should still use an absolute operation
/// deadline around a sequence of reports.
pub const MAX_TOUCH_REPORTS: usize = 256;
/// Maximum simultaneous touch contacts supported in a `mainTouchscreen` report.
pub const MAX_TOUCH_CONTACTS: usize = 5;
/// Upstream pmd3 name for the 5-contact `mainTouchscreen` slot count.
pub const TOUCHSCREEN_CONTACT_COUNT_MAXIMUM: u8 = 5;
/// Bound keyboard input before any report is sent.
pub const MAX_TEXT_LENGTH: usize = 4096;
pub const DEFAULT_TOUCHSCREEN_SERVICE_ID: u64 = 257;
pub const DEFAULT_GESTURE_SERVICE_ID: u64 = 1281;
pub const DEFAULT_KEYBOARD_SERVICE_ID: u64 = 0x0001_0000_2001;
/// Upstream pmd3 names for the static HID surfaces.
pub const DIGITIZER_SURFACE_MAIN_TOUCHSCREEN: u64 = DEFAULT_TOUCHSCREEN_SERVICE_ID;
pub const DIGITIZER_SURFACE_TOUCHSCREEN_GESTURE: u64 = DEFAULT_GESTURE_SERVICE_ID;
pub const KEYBOARD_SURFACE_DEFAULT_SERVICE_ID: u64 = DEFAULT_KEYBOARD_SERVICE_ID;
pub const TOUCHSCREEN_STATE_CONTACT: u8 = 0xc2;
pub const TOUCHSCREEN_STATE_RELEASE: u8 = 0x02;
pub const TOUCHSCREEN_STATE_TOUCHING: u8 = 0xc0;
/// Settle interval after starting the media stream so `backboardd` re-matches
/// HID surfaces as authenticated before the first touch report is sent.
pub const TOUCH_SURFACE_AUTH_SETTLE: Duration = Duration::from_millis(500);
pub const TOUCH_AUTH_SETTLE_SECONDS: f64 = 0.5;
/// Settle interval after `createService` so iOS attaches the virtual keyboard
/// before the first report (preventing a latched Shift on iOS 27.2).
pub const KEYBOARD_ATTACH_SETTLE: Duration = Duration::from_millis(300);
pub const KEYBOARD_ATTACH_SETTLE_SECONDS: f64 = 0.3;
/// Grace period kept after the last Indigo button event before dropping the
/// XPC connection so `dtuhidd` does not lose the final one-way event.
pub const INDIGO_CLOSE_GRACE: Duration = Duration::from_millis(150);
pub const HID_BUTTON_STATE_DOWN: u64 = 1;
pub const HID_BUTTON_STATE_UP: u64 = 2;
pub const HID_BUTTON_STATE_CANCELED: u64 = 3;
pub const DIGITIZER_REPORT_ID: u8 = 0x13;
pub const TOUCHSCREEN_REPORT_ID: u8 = 0x09;
pub const KEYBOARD_REPORT_ID: u8 = 0x01;

/// Errors returned by CoreDevice HID operations.
#[derive(thiserror::Error)]
pub enum HidError {
    #[error("xpc error: {0}")]
    Xpc(#[from] XpcError),
    #[error("HID media authorization error: {0}")]
    Media(#[source] crate::display::DisplayError),
    #[error("HID protocol error: {0}")]
    Protocol(String),
    #[error("CoreDevice HID requires the modern envelope; legacy mode is unsupported")]
    LegacyUnsupported,
    #[error("CoreDevice HID does not support an RSD shim service: {0}")]
    ShimUnsupported(String),
    #[error("CoreDevice HID feature is not advertised by RSD: {0}")]
    FeatureMissing(&'static str),
}

/// An already-negotiated DisplayService media stream used to authorize
/// Universal HID input on current CoreDevice daemons. The provider is owned by
/// the authorized session so its stop operation can never precede HID release.
pub trait HidMediaProvider {
    fn media_session(&mut self) -> &mut MediaStreamSession;
}

impl HidMediaProvider for MediaStreamSession {
    fn media_session(&mut self) -> &mut MediaStreamSession {
        self
    }
}

/// Button transition encoded by `IndigoButtonEvent.payload.state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum ButtonState {
    Down = 1,
    Up = 2,
    Canceled = 3,
}

impl FromStr for ButtonState {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "down" | "press" => Ok(Self::Down),
            "up" | "release" => Ok(Self::Up),
            "canceled" | "cancel" => Ok(Self::Canceled),
            _ => Err(format!(
                "button state must be down, up, or canceled; got {value:?}"
            )),
        }
    }
}

impl fmt::Display for ButtonState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Down => "down",
            Self::Up => "up",
            Self::Canceled => "canceled",
        })
    }
}

/// Hardware buttons supported by Indigo button events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NamedButton {
    Home,
    Lock,
    VolumeUp,
    VolumeDown,
    Siri,
    Action,
    CameraControl,
}

impl NamedButton {
    /// Returns the HID `(usage_page, usage_code)` pair for this button.
    pub const fn usage(self) -> (u64, u64) {
        match self {
            Self::Home => (0x0c, 0x40),
            Self::Lock => (0x0c, 0x30),
            Self::VolumeUp => (0x0c, 0xe9),
            Self::VolumeDown => (0x0c, 0xea),
            Self::Siri => (0x0c, 0xcf),
            Self::Action => BUTTON_ACTION_USAGE,
            Self::CameraControl => BUTTON_CAMERA_CONTROL_USAGE,
        }
    }

    /// Returns the default press hold duration for this button.
    pub const fn default_hold(self) -> Duration {
        match self {
            Self::Home | Self::Lock => Duration::from_millis(50),
            Self::VolumeUp | Self::VolumeDown => Duration::from_millis(100),
            Self::Siri | Self::Action => Duration::from_millis(1000),
            Self::CameraControl => Duration::from_millis(250),
        }
    }

    /// Returns the canonical CLI name for this button.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Lock => "lock",
            Self::VolumeUp => "volume-up",
            Self::VolumeDown => "volume-down",
            Self::Siri => "siri",
            Self::Action => "action",
            Self::CameraControl => "camera-control",
        }
    }
}

impl FromStr for NamedButton {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "home" => Ok(Self::Home),
            "lock" => Ok(Self::Lock),
            "volume-up" | "volume_up" | "volumeup" => Ok(Self::VolumeUp),
            "volume-down" | "volume_down" | "volumedown" => Ok(Self::VolumeDown),
            "siri" => Ok(Self::Siri),
            "action" => Ok(Self::Action),
            "camera-control" | "camera_control" | "cameracontrol" => Ok(Self::CameraControl),
            _ => Err(format!(
                "unknown button {value:?}; expected one of home, lock, volume-up, volume-down, siri, action, camera-control"
            )),
        }
    }
}

impl fmt::Display for NamedButton {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Position of the stateful ring/silent switch encoded by `IndigoButtonEvent.payload.state`.
///
/// The position only holds while the Indigo connection stays open; closing it
/// hands the ringer back to the physical switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u64)]
pub enum MuteSwitchState {
    Ring = 1,
    Silent = 2,
}

impl MuteSwitchState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ring => "ring",
            Self::Silent => "silent",
        }
    }
}

impl FromStr for MuteSwitchState {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "ring" => Ok(Self::Ring),
            "silent" => Ok(Self::Silent),
            _ => Err(format!(
                "mute switch state must be ring or silent; got {value:?}"
            )),
        }
    }
}

impl fmt::Display for MuteSwitchState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Contact lifecycle phase encoded by `IndigoDigitizerEvent.payload.eventType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u64)]
pub enum DigitizerEventType {
    Began = 0,
    Moved = 1,
    Ended = 2,
}

/// Screen edge encoded by `IndigoDigitizerEvent.payload.edge` in the panel's
/// native unrotated orientation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u64)]
pub enum SwipeEdge {
    #[default]
    None = 0,
    Top = 1,
    Left = 2,
    Bottom = 3,
    Right = 4,
}

impl SwipeEdge {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Top => "top",
            Self::Left => "left",
            Self::Bottom => "bottom",
            Self::Right => "right",
        }
    }
}

impl FromStr for SwipeEdge {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "top" => Ok(Self::Top),
            "left" => Ok(Self::Left),
            "bottom" => Ok(Self::Bottom),
            "right" => Ok(Self::Right),
            _ => Err(format!(
                "swipe edge must be none, top, left, bottom, or right; got {value:?}"
            )),
        }
    }
}

impl fmt::Display for SwipeEdge {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Preset angles for a foldable device's hinge control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HingePreset {
    Close,
    HalfOpen,
    Open,
}

impl HingePreset {
    pub const fn degrees(self) -> f64 {
        match self {
            Self::Close => HINGE_CLOSED_DEGREES,
            Self::HalfOpen => HINGE_HALF_OPEN_DEGREES,
            Self::Open => HINGE_OPEN_FLAT_DEGREES,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Close => "close",
            Self::HalfOpen => "halfopen",
            Self::Open => "open",
        }
    }
}

impl FromStr for HingePreset {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "close" | "closed" => Ok(Self::Close),
            "halfopen" | "half-open" | "half_open" => Ok(Self::HalfOpen),
            "open" | "openflat" | "open-flat" => Ok(Self::Open),
            _ => Err(format!(
                "hinge preset must be close, halfopen, or open; got {value:?}"
            )),
        }
    }
}

impl fmt::Display for HingePreset {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Target orientation sent to a foldable's `orientation-picker-control`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FoldableOrientation {
    Portrait,
    LandscapeLeft,
    PortraitUpsideDown,
    LandscapeRight,
}

impl FoldableOrientation {
    /// Returns the exact enum value accepted by `orientation-picker-control`.
    pub const fn as_picker_str(self) -> &'static str {
        match self {
            Self::Portrait => "portrait",
            Self::LandscapeLeft => "landscape-left",
            Self::PortraitUpsideDown => "pud",
            Self::LandscapeRight => "landscape-right",
        }
    }
}

impl FromStr for FoldableOrientation {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "portrait" => Ok(Self::Portrait),
            "landscape-left" | "landscapeleft" => Ok(Self::LandscapeLeft),
            "portrait-upside-down" | "portraitupsidedown" | "pud" => Ok(Self::PortraitUpsideDown),
            "landscape-right" | "landscaperight" => Ok(Self::LandscapeRight),
            _ => Err(format!(
                "orientation must be portrait, landscape-left, portrait-upside-down, or landscape-right; got {value:?}"
            )),
        }
    }
}

impl fmt::Display for FoldableOrientation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_picker_str())
    }
}

/// Display panel metadata used by [`hinge_angle_in_use`] without coupling the
/// `hid` feature to `deviceinfo`.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayPanelState {
    pub is_built_in: bool,
    pub active: Option<bool>,
    pub backlight_state: Option<String>,
    pub area: f64,
}

/// Extract [`DisplayPanelState`] entries from a `getdisplayinfo` XPC dictionary.
pub fn display_panel_states_from_info(info: &XpcValue) -> Vec<DisplayPanelState> {
    let Some(displays) = info
        .as_dict()
        .and_then(|dict| dict.get("displays"))
        .and_then(|value| match value {
            XpcValue::Array(items) => Some(items.as_slice()),
            _ => None,
        })
    else {
        return Vec::new();
    };
    displays
        .iter()
        .filter_map(XpcValue::as_dict)
        .map(|display| {
            let external = matches!(display.get("external"), Some(XpcValue::Bool(true)));
            let active = match display.get("active") {
                Some(XpcValue::Bool(value)) => Some(*value),
                _ => None,
            };
            let backlight_state = display
                .get("backlightState")
                .and_then(XpcValue::as_str)
                .map(str::to_owned);
            let area = display_area_from_dict(display);
            DisplayPanelState {
                is_built_in: !external,
                active,
                backlight_state,
                area,
            }
        })
        .collect()
}

fn display_area_from_dict(display: &IndexMap<String, XpcValue>) -> f64 {
    let Some(XpcValue::Array(bounds)) = display.get("bounds") else {
        return 0.0;
    };
    if bounds.len() != 2 {
        return 0.0;
    }
    let XpcValue::Array(size) = &bounds[1] else {
        return 0.0;
    };
    if size.len() != 2 {
        return 0.0;
    }
    xpc_number(&size[0]) * xpc_number(&size[1])
}

fn xpc_number(value: &XpcValue) -> f64 {
    match value {
        XpcValue::Double(v) => *v,
        XpcValue::Int64(v) => *v as f64,
        XpcValue::Uint64(v) => *v as f64,
        _ => 0.0,
    }
}

/// Returns whether the display list describes a foldable device (more than one
/// built-in panel).
pub fn is_foldable_from_panels(displays: &[DisplayPanelState]) -> bool {
    displays.iter().filter(|d| d.is_built_in).count() > 1
}

/// Returns whether the larger built-in (inner) display of a foldable is
/// currently in use, matching `go-ios/ios/hid/orientation.go`.
///
/// A lit backlight (`"activeOn"`) outranks `active == true` because a dark
/// inner display can remain marked active while the cover panel is lit.
pub fn inner_display_in_use(displays: &[DisplayPanelState]) -> bool {
    let mut in_use_area = 0.0f64;
    let mut largest = 0.0f64;
    let mut best = 0u8;
    for display in displays {
        if !display.is_built_in {
            continue;
        }
        if display.area > largest {
            largest = display.area;
        }
        let mut rank = 0u8;
        if display.backlight_state.as_deref() == Some("activeOn") {
            rank += 2;
        }
        if display.active == Some(true) {
            rank += 1;
        }
        if rank > best {
            in_use_area = display.area;
            best = rank;
        }
    }
    in_use_area > 0.0 && in_use_area == largest
}

/// Returns the hinge angle the device goes by, reconciled with the built-in
/// display currently in use, matching `go-ios/ios/hid/orientation.go`.
pub fn hinge_angle_in_use(read_deg: f64, displays: &[DisplayPanelState]) -> f64 {
    hinge_angle_in_use_checked(read_deg, displays).0
}

/// Like [`hinge_angle_in_use`], also returning whether the clamped sensor read
/// fit the built-in display currently in use.
pub fn hinge_angle_in_use_checked(read_deg: f64, displays: &[DisplayPanelState]) -> (f64, bool) {
    let clamped = read_deg.clamp(HINGE_CLOSED_DEGREES, HINGE_OPEN_FLAT_DEGREES);
    let inner = inner_display_in_use(displays);
    if (inner && clamped > COVER_DISPLAY_MAX_ANGLE) || (!inner && clamped < INNER_DISPLAY_MIN_ANGLE)
    {
        return (clamped, true);
    }
    if inner {
        (HINGE_OPEN_FLAT_DEGREES, false)
    } else {
        (HINGE_CLOSED_DEGREES, false)
    }
}

/// Touch transition.  CoreDevice's report has only contact/release state;
/// move is consequently encoded with the same `0xc2` state as down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
    Cancel,
}

impl TouchPhase {
    pub const fn wire_state(self) -> u8 {
        match self {
            Self::Down | Self::Move => TOUCHSCREEN_STATE_CONTACT,
            Self::Up | Self::Cancel => TOUCHSCREEN_STATE_RELEASE,
        }
    }
}

impl FromStr for TouchPhase {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "down" => Ok(Self::Down),
            "move" | "moved" => Ok(Self::Move),
            "up" | "release" => Ok(Self::Up),
            "cancel" | "canceled" => Ok(Self::Cancel),
            _ => Err(format!(
                "touch phase must be down, move, up, or cancel; got {value:?}"
            )),
        }
    }
}

/// A normalized screen coordinate in the panel's native unrotated orientation.
/// The universal touchscreen report stores each axis as an unsigned 16-bit value,
/// so 0.0 and 1.0 map exactly to 0 and 65535. NaN, infinities, and values
/// outside the display are rejected.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TouchCoordinate {
    pub x: f64,
    pub y: f64,
}

impl TouchCoordinate {
    pub fn new(x: f64, y: f64) -> Result<Self, HidError> {
        if !x.is_finite()
            || !y.is_finite()
            || !(0.0..=1.0).contains(&x)
            || !(0.0..=1.0).contains(&y)
        {
            return Err(HidError::Protocol(
                "touch coordinates must be finite normalized values in 0.0..=1.0".into(),
            ));
        }
        Ok(Self { x, y })
    }

    fn raw(self) -> (u16, u16) {
        // The range check above makes this conversion lossless with respect to
        // the report's domain and prevents NaN-to-integer implementation traps.
        (
            (self.x * 65535.0).round() as u16,
            (self.y * 65535.0).round() as u16,
        )
    }
}

/// A checked HID usage code.  The keyboard bitmap has 240 usable bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct KeyboardUsage(u8);

impl KeyboardUsage {
    pub const fn new(value: u8) -> Option<Self> {
        if value < 240 {
            Some(Self(value))
        } else {
            None
        }
    }

    pub const fn value(self) -> u8 {
        self.0
    }

    pub const fn from_value(value: u16) -> Option<Self> {
        if value < 240 {
            Some(Self(value as u8))
        } else {
            None
        }
    }
}

// Named usages are kept as constants for parity with pmd3 while the wrapper
// type prevents an out-of-range value from entering the 240-bit report.
macro_rules! keyboard_usage_constants {
    ($($name:ident = $value:expr),* $(,)?) => {
        $(pub const $name: KeyboardUsage = KeyboardUsage($value);)*
    };
}

keyboard_usage_constants! {
    KEY_A = 0x04, KEY_B = 0x05, KEY_C = 0x06, KEY_D = 0x07, KEY_E = 0x08,
    KEY_F = 0x09, KEY_G = 0x0a, KEY_H = 0x0b, KEY_I = 0x0c, KEY_J = 0x0d,
    KEY_K = 0x0e, KEY_L = 0x0f, KEY_M = 0x10, KEY_N = 0x11, KEY_O = 0x12,
    KEY_P = 0x13, KEY_Q = 0x14, KEY_R = 0x15, KEY_S = 0x16, KEY_T = 0x17,
    KEY_U = 0x18, KEY_V = 0x19, KEY_W = 0x1a, KEY_X = 0x1b, KEY_Y = 0x1c,
    KEY_Z = 0x1d, KEY_1 = 0x1e, KEY_2 = 0x1f, KEY_3 = 0x20, KEY_4 = 0x21,
    KEY_5 = 0x22, KEY_6 = 0x23, KEY_7 = 0x24, KEY_8 = 0x25, KEY_9 = 0x26,
    KEY_0 = 0x27, KEY_ENTER = 0x28, KEY_ESC = 0x29, KEY_BACKSPACE = 0x2a,
    KEY_TAB = 0x2b, KEY_SPACE = 0x2c, KEY_MINUS = 0x2d, KEY_EQUAL = 0x2e,
    KEY_LBRACKET = 0x2f, KEY_RBRACKET = 0x30, KEY_BACKSLASH = 0x31,
    KEY_SEMICOLON = 0x33, KEY_APOSTROPHE = 0x34, KEY_GRAVE = 0x35,
    KEY_COMMA = 0x36, KEY_DOT = 0x37, KEY_SLASH = 0x38, KEY_CAPS_LOCK = 0x39,
    KEY_F1 = 0x3a, KEY_F2 = 0x3b, KEY_F3 = 0x3c, KEY_F4 = 0x3d,
    KEY_F5 = 0x3e, KEY_F6 = 0x3f, KEY_F7 = 0x40, KEY_F8 = 0x41,
    KEY_F9 = 0x42, KEY_F10 = 0x43, KEY_F11 = 0x44, KEY_F12 = 0x45,
    KEY_RIGHT = 0x4f, KEY_LEFT = 0x50, KEY_DOWN = 0x51, KEY_UP = 0x52,
}

pub const KEY_LEFT_CTRL: KeyboardUsage = KeyboardUsage(0xe0);
pub const KEY_LEFT_SHIFT: KeyboardUsage = KeyboardUsage(0xe1);
pub const KEY_LEFT_ALT: KeyboardUsage = KeyboardUsage(0xe2);
pub const KEY_LEFT_GUI: KeyboardUsage = KeyboardUsage(0xe3);
pub const KEY_RIGHT_CTRL: KeyboardUsage = KeyboardUsage(0xe4);
pub const KEY_RIGHT_SHIFT: KeyboardUsage = KeyboardUsage(0xe5);
pub const KEY_RIGHT_ALT: KeyboardUsage = KeyboardUsage(0xe6);
pub const KEY_RIGHT_GUI: KeyboardUsage = KeyboardUsage(0xe7);

impl TryFrom<u16> for KeyboardUsage {
    type Error = HidError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::from_value(value).ok_or_else(|| {
            HidError::Protocol(format!(
                "keyboard usage {value} is outside the 0..=239 report bitmap"
            ))
        })
    }
}

impl FromStr for KeyboardUsage {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if let Ok(raw) = value.parse::<u16>() {
            return Self::try_from(raw).map_err(|error| error.to_string());
        }
        let name = value.to_ascii_lowercase();
        let usage = match name.as_str() {
            "enter" | "return" => KEY_ENTER,
            "esc" | "escape" => KEY_ESC,
            "backspace" => KEY_BACKSPACE,
            "tab" => KEY_TAB,
            "space" => KEY_SPACE,
            "caps-lock" | "capslock" => KEY_CAPS_LOCK,
            "left-ctrl" | "left-control" => KEY_LEFT_CTRL,
            "left-shift" => KEY_LEFT_SHIFT,
            "left-alt" | "left-option" => KEY_LEFT_ALT,
            "left-gui" | "left-command" => KEY_LEFT_GUI,
            "right-ctrl" | "right-control" => KEY_RIGHT_CTRL,
            "right-shift" => KEY_RIGHT_SHIFT,
            "right-alt" | "right-option" => KEY_RIGHT_ALT,
            "right-gui" | "right-command" => KEY_RIGHT_GUI,
            _ if value.chars().count() == 1 => ascii_usage(value.chars().next().unwrap())
                .map(|(usage, _)| usage)
                .ok_or_else(|| format!("unsupported keyboard usage {value:?}"))?,
            _ => return Err(format!("unknown keyboard usage {value:?}")),
        };
        Ok(usage)
    }
}

/// Modifier usages are ordinary HID usages, but this type prevents callers
/// from accidentally passing a modifier bitmask as a usage code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum KeyboardModifier {
    LeftControl = 0xe0,
    LeftShift = 0xe1,
    LeftAlt = 0xe2,
    LeftGui = 0xe3,
    RightControl = 0xe4,
    RightShift = 0xe5,
    RightAlt = 0xe6,
    RightGui = 0xe7,
}

impl KeyboardModifier {
    pub const fn usage(self) -> KeyboardUsage {
        KeyboardUsage(self as u8)
    }
}

/// Build the exact 39-byte universal keyboard report used by pmd3.
pub fn build_keyboard_report(usage_codes: &[KeyboardUsage], timestamp: Option<u64>) -> Bytes {
    let mut report = [0u8; 39];
    report[0] = KEYBOARD_REPORT_ID;
    for usage in usage_codes {
        let value = usage.value();
        report[1 + usize::from(value / 8)] |= 1 << (value % 8);
    }
    report[31..37].copy_from_slice(
        &(timestamp.unwrap_or_else(monotonic_timestamp) & ((1 << 48) - 1)).to_le_bytes()[..6],
    );
    Bytes::copy_from_slice(&report)
}

/// Build the exact 19-byte digitizer report used by pmd3.
pub fn build_digitizer_report(x: i32, y: i32, timestamp: Option<u64>) -> Bytes {
    let mut report = [0u8; 19];
    report[0] = DIGITIZER_REPORT_ID;
    report[1..5].copy_from_slice(&x.to_le_bytes());
    report[5..9].copy_from_slice(&y.to_le_bytes());
    report[11..17].copy_from_slice(
        &(timestamp.unwrap_or_else(monotonic_timestamp) & ((1 << 48) - 1)).to_le_bytes()[..6],
    );
    Bytes::copy_from_slice(&report)
}

/// One raw contact in a multi-contact `mainTouchscreen` report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TouchContact {
    /// Stable `0..4` (`0..MAX_TOUCH_CONTACTS`) identity for the lifetime of this contact.
    pub identity: u8,
    pub phase: TouchPhase,
    pub x: u16,
    pub y: u16,
}

pub type TouchscreenContact = TouchContact;

impl TouchContact {
    pub const fn new(identity: u8, phase: TouchPhase, x: u16, y: u16) -> Self {
        Self {
            identity,
            phase,
            x,
            y,
        }
    }

    pub const fn is_touching(self) -> bool {
        matches!(self.phase, TouchPhase::Down | TouchPhase::Move)
    }

    pub const fn wire_state(self) -> u8 {
        if self.is_touching() {
            TOUCHSCREEN_STATE_TOUCHING | self.identity
        } else {
            self.identity
        }
    }
}

/// One normalized contact in a multi-contact `mainTouchscreen` report.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MultiTouchPoint {
    /// Stable `0..4` (`0..MAX_TOUCH_CONTACTS`) identity for the lifetime of this contact.
    pub identity: u8,
    pub phase: TouchPhase,
    pub coordinate: TouchCoordinate,
}

impl MultiTouchPoint {
    pub const fn new(identity: u8, phase: TouchPhase, coordinate: TouchCoordinate) -> Self {
        Self {
            identity,
            phase,
            coordinate,
        }
    }

    pub fn to_raw(self) -> TouchContact {
        let (x, y) = self.coordinate.raw();
        TouchContact {
            identity: self.identity,
            phase: self.phase,
            x,
            y,
        }
    }
}

/// Build the exact 58-byte multi-contact `mainTouchscreen` report (`0x09`) used by pmd3.
///
/// Up to [`MAX_TOUCH_CONTACTS`] (5) contacts can be encoded in a single report,
/// each with a unique identity in `0..MAX_TOUCH_CONTACTS` (`0..=4`).
pub fn build_multitouch_report(
    contacts: &[TouchContact],
    timestamp: Option<u64>,
) -> Result<Bytes, HidError> {
    if contacts.len() > MAX_TOUCH_CONTACTS {
        return Err(HidError::Protocol(format!(
            "at most {MAX_TOUCH_CONTACTS} contacts per report, got {}",
            contacts.len()
        )));
    }
    let mut seen_identities = 0u8;
    for contact in contacts {
        if usize::from(contact.identity) >= MAX_TOUCH_CONTACTS {
            return Err(HidError::Protocol(format!(
                "contact identity must be 0..={}, got {}",
                MAX_TOUCH_CONTACTS - 1,
                contact.identity
            )));
        }
        let bit = 1u8 << contact.identity;
        if (seen_identities & bit) != 0 {
            return Err(HidError::Protocol(format!(
                "duplicate contact identity {}",
                contact.identity
            )));
        }
        seen_identities |= bit;
    }
    let mut report = [0u8; 58];
    report[0] = TOUCHSCREEN_REPORT_ID;
    report[1] = contacts.len() as u8;
    report[2] = TOUCHSCREEN_CONTACT_COUNT_MAXIMUM;
    for (index, contact) in contacts.iter().enumerate() {
        let offset = 3 + index * 5;
        report[offset] = contact.wire_state();
        report[offset + 1..offset + 3].copy_from_slice(&contact.x.to_le_bytes());
        report[offset + 3..offset + 5].copy_from_slice(&contact.y.to_le_bytes());
    }
    report[40] = 0x02;
    report[44..50].copy_from_slice(
        &(timestamp.unwrap_or_else(monotonic_timestamp) & ((1 << 48) - 1)).to_le_bytes()[..6],
    );
    Ok(Bytes::copy_from_slice(&report))
}

/// Build the exact 58-byte single-contact touchscreen report used by pmd3.
pub fn build_touchscreen_report(
    phase: TouchPhase,
    x: u16,
    y: u16,
    timestamp: Option<u64>,
) -> Bytes {
    let mut report = [0u8; 58];
    report[0] = TOUCHSCREEN_REPORT_ID;
    report[1] = 0x01;
    report[2] = 0x05;
    report[3] = phase.wire_state();
    report[4..6].copy_from_slice(&x.to_le_bytes());
    report[6..8].copy_from_slice(&y.to_le_bytes());
    report[40] = 0x02;
    report[44..50].copy_from_slice(
        &(timestamp.unwrap_or_else(monotonic_timestamp) & ((1 << 48) - 1)).to_le_bytes()[..6],
    );
    Bytes::copy_from_slice(&report)
}

fn monotonic_timestamp() -> u64 {
    // HID timestamps are only compared by the device, and pmd3 uses a
    // monotonic nanosecond clock truncated to 48 bits.
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

fn dict(entries: impl IntoIterator<Item = (&'static str, XpcValue)>) -> XpcValue {
    XpcValue::Dictionary(
        entries
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
    )
}

fn ensure_common(
    mode: CoreDeviceEnvelopeMode,
    features: Option<&[String]>,
    required: &'static str,
) -> Result<(), HidError> {
    if mode == CoreDeviceEnvelopeMode::Legacy {
        return Err(HidError::LegacyUnsupported);
    }
    if features.is_some_and(|items| !items.is_empty() && !items.iter().any(|item| item == required))
    {
        return Err(HidError::FeatureMissing(required));
    }
    Ok(())
}

fn ensure_canonical(metadata: &ResolvedServiceMetadata) -> Result<(), HidError> {
    if metadata.resolved_service_name.ends_with(".shim.remote") {
        return Err(HidError::ShimUnsupported(
            metadata.resolved_service_name.clone(),
        ));
    }
    Ok(())
}

/// Indigo button service client.
pub struct IndigoHidServiceClient {
    client: XpcClient,
    envelope_mode: CoreDeviceEnvelopeMode,
    service_features: Option<Vec<String>>,
    last_send: Option<tokio::time::Instant>,
}

pub type IndigoHIDService = IndigoHidServiceClient;

impl IndigoHidServiceClient {
    pub fn new(client: XpcClient) -> Self {
        Self::new_with_mode(client, CoreDeviceEnvelopeMode::Modern)
    }

    pub fn new_with_features<I, S>(client: XpcClient, features: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            client,
            envelope_mode: CoreDeviceEnvelopeMode::Modern,
            service_features: Some(features.into_iter().map(Into::into).collect()),
            last_send: None,
        }
    }

    pub fn new_with_mode(client: XpcClient, envelope_mode: CoreDeviceEnvelopeMode) -> Self {
        Self {
            client,
            envelope_mode,
            service_features: None,
            last_send: None,
        }
    }

    pub fn from_resolved_metadata(
        client: XpcClient,
        metadata: &ResolvedServiceMetadata,
    ) -> Result<Self, HidError> {
        ensure_canonical(metadata)?;
        Ok(Self::new_with_features(client, metadata.features.clone()))
    }

    pub fn supports_buttons(&self) -> bool {
        self.service_features.as_deref().map_or(true, |items| {
            items.is_empty() || items.iter().any(|item| item == BUTTON_FEATURE)
        })
    }

    pub fn supports_digitizer(&self) -> bool {
        self.service_features.as_deref().map_or(true, |items| {
            items.is_empty() || items.iter().any(|item| item == DIGITIZER_FEATURE)
        })
    }

    pub fn supports_vendor_defined(&self) -> bool {
        self.service_features.as_deref().map_or(true, |items| {
            items.is_empty() || items.iter().any(|item| item == VENDOR_DEFINED_FEATURE)
        })
    }

    pub async fn send_button(
        &mut self,
        usage_page: u16,
        usage_code: u16,
        state: ButtonState,
    ) -> Result<(), HidError> {
        ensure_common(
            self.envelope_mode,
            self.service_features.as_deref(),
            BUTTON_FEATURE,
        )?;
        let request = build_button_request(usage_page, usage_code, state);
        // pmd3 deliberately uses send_request here: Indigo button events are
        // one-way and waiting for a synthetic reply can deadlock older daemons.
        self.client.send(request).await?;
        self.last_send = Some(tokio::time::Instant::now());
        Ok(())
    }

    /// Move the stateful ring/silent switch to `state` for the lifetime of this
    /// Indigo connection. Call [`Self::close`] after the caller stops holding it.
    pub async fn set_mute_switch(&mut self, state: MuteSwitchState) -> Result<(), HidError> {
        ensure_common(
            self.envelope_mode,
            self.service_features.as_deref(),
            BUTTON_FEATURE,
        )?;
        let request = build_mute_switch_request(state);
        self.client.send(request).await?;
        self.last_send = Some(tokio::time::Instant::now());
        Ok(())
    }

    /// Send one `IndigoDigitizerEvent` with normalized coordinates in the
    /// panel's native unrotated orientation.
    pub async fn send_digitizer_event(
        &mut self,
        event_type: DigitizerEventType,
        point_one: TouchCoordinate,
        point_two: Option<TouchCoordinate>,
        edge: SwipeEdge,
        display_id: u64,
    ) -> Result<(), HidError> {
        ensure_common(
            self.envelope_mode,
            self.service_features.as_deref(),
            DIGITIZER_FEATURE,
        )?;
        let request =
            build_digitizer_event_request(event_type, point_one, point_two, edge, display_id)?;
        self.client.send(request).await?;
        self.last_send = Some(tokio::time::Instant::now());
        Ok(())
    }

    /// Tap a normalized coordinate (in the panel's native unrotated orientation)
    /// over `IndigoDigitizerEvent`.
    pub async fn indigo_tap(
        &mut self,
        point: TouchCoordinate,
        hold: Duration,
        display_id: u64,
    ) -> Result<(), HidError> {
        validate_touch_coordinate(point)?;
        self.send_digitizer_event(
            DigitizerEventType::Began,
            point,
            None,
            SwipeEdge::None,
            display_id,
        )
        .await?;
        if !hold.is_zero() {
            tokio::time::sleep(hold).await;
        }
        self.send_digitizer_event(
            DigitizerEventType::Ended,
            point,
            None,
            SwipeEdge::None,
            display_id,
        )
        .await
    }

    /// Swipe between two normalized coordinates (in the panel's native unrotated
    /// orientation) over `IndigoDigitizerEvent`, optionally tagging an edge for
    /// system gestures.
    pub async fn indigo_swipe(
        &mut self,
        start: TouchCoordinate,
        end: TouchCoordinate,
        duration: Duration,
        steps: usize,
        edge: SwipeEdge,
        display_id: u64,
    ) -> Result<(), HidError> {
        validate_touch_coordinate(start)?;
        validate_touch_coordinate(end)?;
        if steps == 0 || steps > MAX_TOUCH_REPORTS {
            return Err(HidError::Protocol(format!(
                "indigo swipe steps must be in 1..={MAX_TOUCH_REPORTS}, got {steps}"
            )));
        }
        let step_delay = duration / steps as u32;
        for step in 0..=steps {
            let point = if step == 0 {
                start
            } else if step == steps {
                end
            } else {
                interpolate_coordinate(start, end, step as f64 / steps as f64)?
            };
            if step > 0 && !step_delay.is_zero() {
                tokio::time::sleep(step_delay).await;
            }
            let event_type = if step == 0 {
                DigitizerEventType::Began
            } else {
                DigitizerEventType::Moved
            };
            self.send_digitizer_event(event_type, point, None, edge, display_id)
                .await?;
        }
        self.send_digitizer_event(DigitizerEventType::Ended, end, None, edge, display_id)
            .await
    }

    /// Perform an edge-initiated swipe over `IndigoDigitizerEvent`.
    pub async fn edge_swipe(
        &mut self,
        edge: SwipeEdge,
        start: TouchCoordinate,
        end: TouchCoordinate,
        duration: Duration,
        display_id: u64,
    ) -> Result<(), HidError> {
        self.indigo_swipe(start, end, duration, 20, edge, display_id)
            .await
    }

    /// Perform a two-finger pinch/zoom centered on `center` (in the panel's
    /// native unrotated orientation) over `IndigoDigitizerEvent`.
    pub async fn indigo_pinch(
        &mut self,
        center: TouchCoordinate,
        start_radius: f64,
        end_radius: f64,
        duration: Duration,
        steps: usize,
        display_id: u64,
    ) -> Result<(), HidError> {
        validate_touch_coordinate(center)?;
        if !start_radius.is_finite()
            || !end_radius.is_finite()
            || start_radius < 0.0
            || end_radius < 0.0
        {
            return Err(HidError::Protocol(
                "pinch radii must be finite non-negative values".into(),
            ));
        }
        if steps == 0 || steps > MAX_TOUCH_REPORTS {
            return Err(HidError::Protocol(format!(
                "indigo pinch steps must be in 1..={MAX_TOUCH_REPORTS}, got {steps}"
            )));
        }
        let (start_one, start_two) = pinch_points(center, start_radius)?;
        let (end_one, end_two) = pinch_points(center, end_radius)?;
        let step_delay = duration / steps as u32;
        for step in 0..=steps {
            let (point_one, point_two) = if step == 0 {
                (start_one, start_two)
            } else if step == steps {
                (end_one, end_two)
            } else {
                let radius =
                    start_radius + (end_radius - start_radius) * (step as f64 / steps as f64);
                pinch_points(center, radius)?
            };
            if step > 0 && !step_delay.is_zero() {
                tokio::time::sleep(step_delay).await;
            }
            let event_type = if step == 0 {
                DigitizerEventType::Began
            } else {
                DigitizerEventType::Moved
            };
            self.send_digitizer_event(
                event_type,
                point_one,
                Some(point_two),
                SwipeEdge::None,
                display_id,
            )
            .await?;
        }
        self.send_digitizer_event(
            DigitizerEventType::Ended,
            end_one,
            Some(end_two),
            SwipeEdge::None,
            display_id,
        )
        .await
    }

    /// Set a foldable device's hinge angle in degrees (`0.0..=180.0`) via
    /// Apple Virtualization vendor-defined HID events.
    pub async fn set_hinge_angle(&mut self, degrees: f64) -> Result<(), HidError> {
        ensure_common(
            self.envelope_mode,
            self.service_features.as_deref(),
            VENDOR_DEFINED_FEATURE,
        )?;
        let request = build_hinge_angle_request(degrees)?;
        self.client.send(request).await?;
        self.last_send = Some(tokio::time::Instant::now());
        Ok(())
    }

    /// Set a foldable device's orientation via `orientation-picker-control`.
    pub async fn set_foldable_orientation(
        &mut self,
        orientation: FoldableOrientation,
    ) -> Result<(), HidError> {
        ensure_common(
            self.envelope_mode,
            self.service_features.as_deref(),
            VENDOR_DEFINED_FEATURE,
        )?;
        let request = build_foldable_orientation_request(orientation);
        self.client.send(request).await?;
        self.last_send = Some(tokio::time::Instant::now());
        Ok(())
    }

    /// Wait for any remaining [`INDIGO_CLOSE_GRACE`] interval after the last
    /// button send before dropping the underlying XPC connection so `dtuhidd`
    /// receives the final one-way event.
    pub async fn close(self) -> Result<(), HidError> {
        if let Some(last_send) = self.last_send {
            if let Some(target) = last_send.checked_add(INDIGO_CLOSE_GRACE) {
                if target > tokio::time::Instant::now() {
                    tokio::time::sleep_until(target).await;
                }
            }
        }
        drop(self.client);
        Ok(())
    }
}

/// Universal HID service client.
pub struct UniversalHidServiceClient {
    client: XpcClient,
    envelope_mode: CoreDeviceEnvelopeMode,
    service_features: Option<Vec<String>>,
}

pub type UniversalHIDServiceService = UniversalHidServiceClient;

impl UniversalHidServiceClient {
    pub fn new(client: XpcClient) -> Self {
        Self::new_with_mode(client, CoreDeviceEnvelopeMode::Modern)
    }

    pub fn new_with_features<I, S>(client: XpcClient, features: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            client,
            envelope_mode: CoreDeviceEnvelopeMode::Modern,
            service_features: Some(features.into_iter().map(Into::into).collect()),
        }
    }

    pub fn new_with_mode(client: XpcClient, envelope_mode: CoreDeviceEnvelopeMode) -> Self {
        Self {
            client,
            envelope_mode,
            service_features: None,
        }
    }

    pub fn from_resolved_metadata(
        client: XpcClient,
        metadata: &ResolvedServiceMetadata,
    ) -> Result<Self, HidError> {
        ensure_canonical(metadata)?;
        Ok(Self::new_with_features(client, metadata.features.clone()))
    }

    pub fn supports_universal_hid(&self) -> bool {
        self.service_features.as_deref().map_or(true, |items| {
            items.is_empty() || items.iter().any(|item| item == UNIVERSAL_FEATURE)
        })
    }

    pub async fn list_services(&mut self) -> Result<XpcValue, HidError> {
        ensure_common(
            self.envelope_mode,
            self.service_features.as_deref(),
            UNIVERSAL_FEATURE,
        )?;
        let response = self
            .client
            .call(universal_request(dict([(
                "connectedServices",
                XpcValue::Dictionary(IndexMap::new()),
            )])))
            .await?;
        parse_direct_response(response)
    }

    /// Upstream-compatible spelling for [`Self::list_services`].
    pub async fn list_connected_services(&mut self) -> Result<XpcValue, HidError> {
        self.list_services().await
    }

    /// Return the `_ServiceID` of the touchscreen matching `display_unique_id`
    /// (`displayUUID` in `listconnectedservices`), falling back to
    /// [`DEFAULT_TOUCHSCREEN_SERVICE_ID`] when no match is present or when
    /// `display_unique_id` is `None`.
    pub async fn touchscreen_service_id(
        &mut self,
        display_unique_id: Option<&str>,
    ) -> Result<u64, HidError> {
        let Some(unique_id) = display_unique_id else {
            return Ok(DEFAULT_TOUCHSCREEN_SERVICE_ID);
        };
        let response = self.list_services().await?;
        Ok(find_touchscreen_service_id(&response, unique_id))
    }

    /// Interpolate up to [`MAX_TOUCH_CONTACTS`] simultaneous normalized finger
    /// tracks (in the panel's native unrotated orientation) on `service_id`.
    ///
    /// With `steps == 0`, fingers are held stationary for `duration` (multi-tap).
    pub async fn multi_drag(
        &mut self,
        tracks: &[Vec<TouchCoordinate>],
        duration: Duration,
        steps: usize,
        service_id: u64,
    ) -> Result<(), HidError> {
        if tracks.is_empty() || tracks.len() > MAX_TOUCH_CONTACTS {
            return Err(HidError::Protocol(format!(
                "multi_drag requires 1..={MAX_TOUCH_CONTACTS} tracks, got {}",
                tracks.len()
            )));
        }
        if steps > MAX_TOUCH_REPORTS {
            return Err(HidError::Protocol(format!(
                "multi_drag steps must be in 0..={MAX_TOUCH_REPORTS}, got {steps}"
            )));
        }
        for track in tracks {
            if track.is_empty() {
                return Err(HidError::Protocol(
                    "multi_drag tracks must contain at least one coordinate".into(),
                ));
            }
            for coord in track {
                validate_touch_coordinate(*coord)?;
            }
        }
        let down = sample_tracks_frame(tracks, 0.0, TouchPhase::Down)?;
        self.send_multitouch(&down, service_id, None).await?;
        if steps == 0 {
            if !duration.is_zero() {
                tokio::time::sleep(duration).await;
            }
        } else {
            let step_delay = duration / steps as u32;
            for step in 1..=steps {
                if !step_delay.is_zero() {
                    tokio::time::sleep(step_delay).await;
                }
                let frame =
                    sample_tracks_frame(tracks, step as f64 / steps as f64, TouchPhase::Move)?;
                self.send_multitouch(&frame, service_id, None).await?;
            }
        }
        let up = sample_tracks_frame(tracks, 1.0, TouchPhase::Up)?;
        self.send_multitouch(&up, service_id, None).await
    }

    /// Send the empty Apple Virtualization report to [`VIRTUALIZATION_SERVICE_ID`]
    /// to unstick a foldable's orientation picker after a reboot.
    ///
    /// Callers closing the connection immediately afterward should sleep for
    /// [`VIRTUALIZATION_CLOSE_GRACE`] first so `dtuhidd` does not drop the
    /// one-way report.
    pub async fn send_unstick_virtualization_report(&mut self) -> Result<(), HidError> {
        self.send_report(
            VIRTUALIZATION_SERVICE_ID,
            Bytes::from_static(&EMPTY_VIRTUALIZATION_REPORT),
        )
        .await
    }

    pub async fn send_report(&mut self, service_id: u64, report: Bytes) -> Result<(), HidError> {
        ensure_common(
            self.envelope_mode,
            self.service_features.as_deref(),
            UNIVERSAL_FEATURE,
        )?;
        if report.is_empty() || report.len() > SIDE_CHANNEL_REPORT_LIMIT {
            return Err(HidError::Protocol(format!(
                "HID report length {} is outside 1..={SIDE_CHANNEL_REPORT_LIMIT}",
                report.len()
            )));
        }
        self.client
            .send(build_send_report_request(service_id, report))
            .await?;
        Ok(())
    }

    pub async fn send_digitizer(
        &mut self,
        x: i32,
        y: i32,
        service_id: u64,
        timestamp: Option<u64>,
    ) -> Result<(), HidError> {
        self.send_report(service_id, build_digitizer_report(x, y, timestamp))
            .await
    }

    pub async fn send_touchscreen(
        &mut self,
        phase: TouchPhase,
        coordinate: TouchCoordinate,
        service_id: u64,
        timestamp: Option<u64>,
    ) -> Result<(), HidError> {
        let (x, y) = coordinate.raw();
        self.send_report(service_id, build_touchscreen_report(phase, x, y, timestamp))
            .await
    }

    pub async fn send_touchscreen_raw(
        &mut self,
        phase: TouchPhase,
        x: u16,
        y: u16,
        service_id: u64,
        timestamp: Option<u64>,
    ) -> Result<(), HidError> {
        self.send_report(service_id, build_touchscreen_report(phase, x, y, timestamp))
            .await
    }

    pub async fn send_multitouch(
        &mut self,
        contacts: &[MultiTouchPoint],
        service_id: u64,
        timestamp: Option<u64>,
    ) -> Result<(), HidError> {
        let raw_contacts = contacts
            .iter()
            .copied()
            .map(MultiTouchPoint::to_raw)
            .collect::<Vec<_>>();
        self.send_multitouch_raw(&raw_contacts, service_id, timestamp)
            .await
    }

    pub async fn send_multitouch_raw(
        &mut self,
        contacts: &[TouchContact],
        service_id: u64,
        timestamp: Option<u64>,
    ) -> Result<(), HidError> {
        let report = build_multitouch_report(contacts, timestamp)?;
        self.send_report(service_id, report).await
    }

    pub async fn create_keyboard_service(
        &mut self,
        service_id: u64,
        product: &str,
        manufacturer: &str,
        vendor_id: i64,
        product_id: i64,
    ) -> Result<u64, HidError> {
        ensure_common(
            self.envelope_mode,
            self.service_features.as_deref(),
            UNIVERSAL_FEATURE,
        )?;
        if product.is_empty() || manufacturer.is_empty() || vendor_id < 0 || product_id < 0 {
            return Err(HidError::Protocol(
                "keyboard product/manufacturer must be non-empty and IDs non-negative".into(),
            ));
        }
        let service =
            keyboard_service_dictionary(service_id, product, manufacturer, vendor_id, product_id);
        let response = self
            .client
            .call(build_create_keyboard_request(service))
            .await?;
        let output = parse_direct_response(response)?;
        let resolved_id = match output.as_dict().and_then(|items| items.get("serviceID")) {
            None => service_id,
            Some(XpcValue::Uint64(value)) => *value,
            Some(XpcValue::Int64(value)) if *value >= 0 => *value as u64,
            Some(_) => {
                return Err(HidError::Protocol(
                    "HID createService response has an invalid serviceID".into(),
                ))
            }
        };
        tokio::time::sleep(KEYBOARD_ATTACH_SETTLE).await;
        Ok(resolved_id)
    }

    pub async fn send_keyboard(
        &mut self,
        service_id: u64,
        usage_codes: &[KeyboardUsage],
        timestamp: Option<u64>,
    ) -> Result<(), HidError> {
        self.send_report(service_id, build_keyboard_report(usage_codes, timestamp))
            .await
    }

    pub fn keyboard_session(&mut self, service_id: u64) -> KeyboardSession<'_> {
        KeyboardSession {
            service: self,
            service_id,
            pressed: Vec::new(),
            closed: false,
        }
    }

    pub fn touch_session(&mut self, service_id: u64) -> TouchSession<'_> {
        TouchSession {
            service: self,
            service_id,
            active_contact: None,
            last_coordinate: None,
            report_count: 0,
            closed: false,
        }
    }

    /// Start a touch session with a DisplayService stream that has already
    /// completed media negotiation. The media stream is retained by the
    /// returned session and is stopped only after the HID release report.
    pub fn touch_session_with_media<P: HidMediaProvider>(
        &mut self,
        service_id: u64,
        media: P,
    ) -> AuthorizedTouchSession<'_, P> {
        AuthorizedTouchSession {
            session: self.touch_session(service_id),
            media,
            media_closed: false,
        }
    }

    /// Start a keyboard session with an authenticated media provider. This is
    /// additive to [`Self::keyboard_session`] for callers targeting daemons
    /// that do not require the display authorization side channel.
    pub fn keyboard_session_with_media<P: HidMediaProvider>(
        &mut self,
        service_id: u64,
        media: P,
    ) -> AuthorizedKeyboardSession<'_, P> {
        AuthorizedKeyboardSession {
            session: self.keyboard_session(service_id),
            media,
            media_closed: false,
        }
    }
}

fn universal_request(payload: XpcValue) -> XpcValue {
    dict([
        (
            "featureIdentifier",
            XpcValue::String(UNIVERSAL_FEATURE.into()),
        ),
        (
            "messageType",
            XpcValue::String(UNIVERSAL_MESSAGE_TYPE.into()),
        ),
        ("payload", payload),
    ])
}

fn build_button_request(usage_page: u16, usage_code: u16, state: ButtonState) -> XpcValue {
    dict([
        ("messageType", XpcValue::String(BUTTON_MESSAGE_TYPE.into())),
        (
            "payload",
            dict([
                ("state", XpcValue::Uint64(state as u64)),
                ("usagePage", XpcValue::Uint64(u64::from(usage_page))),
                ("usageCode", XpcValue::Uint64(u64::from(usage_code))),
            ]),
        ),
        ("featureIdentifier", XpcValue::String(BUTTON_FEATURE.into())),
    ])
}

fn build_mute_switch_request(state: MuteSwitchState) -> XpcValue {
    dict([
        ("messageType", XpcValue::String(BUTTON_MESSAGE_TYPE.into())),
        (
            "payload",
            dict([
                ("state", XpcValue::Uint64(state as u64)),
                ("usagePage", XpcValue::Uint64(MUTE_SWITCH_USAGE.0)),
                ("usageCode", XpcValue::Uint64(MUTE_SWITCH_USAGE.1)),
            ]),
        ),
        ("featureIdentifier", XpcValue::String(BUTTON_FEATURE.into())),
    ])
}

fn validate_touch_coordinate(coord: TouchCoordinate) -> Result<(), HidError> {
    if !coord.x.is_finite()
        || !coord.y.is_finite()
        || !(0.0..=1.0).contains(&coord.x)
        || !(0.0..=1.0).contains(&coord.y)
    {
        return Err(HidError::Protocol(
            "touch coordinates must be finite normalized values in 0.0..=1.0".into(),
        ));
    }
    Ok(())
}

fn interpolate_coordinate(
    start: TouchCoordinate,
    end: TouchCoordinate,
    t: f64,
) -> Result<TouchCoordinate, HidError> {
    TouchCoordinate::new(
        (start.x + (end.x - start.x) * t).clamp(0.0, 1.0),
        (start.y + (end.y - start.y) * t).clamp(0.0, 1.0),
    )
}

fn pinch_points(
    center: TouchCoordinate,
    radius: f64,
) -> Result<(TouchCoordinate, TouchCoordinate), HidError> {
    let one = TouchCoordinate::new(center.x - radius, center.y)?;
    let two = TouchCoordinate::new(center.x + radius, center.y)?;
    Ok((one, two))
}

fn sample_track(track: &[TouchCoordinate], t: f64) -> Result<TouchCoordinate, HidError> {
    if track.len() == 1 || t <= 0.0 {
        return Ok(track[0]);
    }
    let seg_count = track.len() - 1;
    if t >= 1.0 {
        return Ok(track[seg_count]);
    }
    let scaled = t * seg_count as f64;
    let index = (scaled.floor() as usize).min(seg_count - 1);
    let local_t = scaled - index as f64;
    interpolate_coordinate(track[index], track[index + 1], local_t)
}

fn sample_tracks_frame(
    tracks: &[Vec<TouchCoordinate>],
    t: f64,
    phase: TouchPhase,
) -> Result<Vec<MultiTouchPoint>, HidError> {
    tracks
        .iter()
        .enumerate()
        .map(|(identity, track)| {
            let coordinate = sample_track(track, t)?;
            Ok(MultiTouchPoint::new(identity as u8, phase, coordinate))
        })
        .collect()
}

fn build_digitizer_event_request(
    event_type: DigitizerEventType,
    point_one: TouchCoordinate,
    point_two: Option<TouchCoordinate>,
    edge: SwipeEdge,
    display_id: u64,
) -> Result<XpcValue, HidError> {
    validate_touch_coordinate(point_one)?;
    let mut payload = IndexMap::new();
    payload.insert(
        "pointOne".to_string(),
        dict([
            ("x", XpcValue::Double(point_one.x)),
            ("y", XpcValue::Double(point_one.y)),
        ]),
    );
    if let Some(second) = point_two {
        validate_touch_coordinate(second)?;
        payload.insert(
            "pointTwo".to_string(),
            dict([
                ("x", XpcValue::Double(second.x)),
                ("y", XpcValue::Double(second.y)),
            ]),
        );
    }
    payload.insert("eventType".to_string(), XpcValue::Uint64(event_type as u64));
    payload.insert("edge".to_string(), XpcValue::Uint64(edge as u64));
    payload.insert("target".to_string(), XpcValue::Uint64(display_id));

    Ok(dict([
        (
            "featureIdentifier",
            XpcValue::String(DIGITIZER_FEATURE.into()),
        ),
        (
            "messageType",
            XpcValue::String(DIGITIZER_MESSAGE_TYPE.into()),
        ),
        ("payload", XpcValue::Dictionary(payload)),
    ]))
}

fn find_touchscreen_service_id(response: &XpcValue, display_unique_id: &str) -> u64 {
    if let Some(services) = response
        .as_dict()
        .and_then(|dict| dict.get("connectedServices"))
        .and_then(|value| match value {
            XpcValue::Array(items) => Some(items.as_slice()),
            _ => None,
        })
    {
        for service in services {
            let Some(dict) = service.as_dict() else {
                continue;
            };
            let matches_uuid = dict
                .get("displayUUID")
                .and_then(XpcValue::as_str)
                .is_some_and(|uuid| uuid == display_unique_id);
            if !matches_uuid {
                continue;
            }
            match dict.get("_ServiceID") {
                Some(XpcValue::Uint64(id)) => return *id,
                Some(XpcValue::Int64(id)) if *id >= 0 => return *id as u64,
                _ => continue,
            }
        }
    }
    DEFAULT_TOUCHSCREEN_SERVICE_ID
}

enum VirtualizationValue<'a> {
    Double(f64),
    String(&'a str),
}

fn encode_virtualization_control(
    control: &str,
    kind: &str,
    value: VirtualizationValue<'_>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(&VIRTUALIZATION_HEADER);
    append_virtualization_string(&mut out, VIRTUALIZATION_KEY, "provider");
    append_virtualization_string(&mut out, VIRTUALIZATION_STRING, VIRTUALIZATION_PROVIDER);
    append_virtualization_string(&mut out, VIRTUALIZATION_KEY, "source");
    append_virtualization_string(&mut out, VIRTUALIZATION_STRING, control);
    append_virtualization_string(&mut out, VIRTUALIZATION_KEY, "type");
    append_virtualization_string(&mut out, VIRTUALIZATION_STRING, kind);
    append_virtualization_string(&mut out, VIRTUALIZATION_KEY, "value");
    match value {
        VirtualizationValue::String(text) => {
            append_virtualization_string(
                &mut out,
                VIRTUALIZATION_STRING | VIRTUALIZATION_LAST,
                text,
            );
        }
        VirtualizationValue::Double(number) => {
            out.extend_from_slice(&[
                VIRTUALIZATION_DOUBLE_HEADER,
                0x00,
                0x00,
                VIRTUALIZATION_DOUBLE | VIRTUALIZATION_LAST,
            ]);
            out.extend_from_slice(&number.to_bits().to_le_bytes());
        }
    }
    out
}

fn append_virtualization_string(out: &mut Vec<u8>, typ: u8, text: &str) {
    let extra_nul = usize::from((typ & !VIRTUALIZATION_LAST) == VIRTUALIZATION_KEY);
    let len = text.len() + extra_nul;
    out.extend_from_slice(&[len as u8, (len >> 8) as u8, (len >> 16) as u8, typ]);
    out.extend_from_slice(text.as_bytes());
    if extra_nul != 0 {
        out.push(0);
    }
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

fn build_virtualization_request(
    control: &str,
    kind: &str,
    value: VirtualizationValue<'_>,
) -> XpcValue {
    let data = encode_virtualization_control(control, kind, value);
    dict([
        (
            "featureIdentifier",
            XpcValue::String(VENDOR_DEFINED_FEATURE.into()),
        ),
        (
            "messageType",
            XpcValue::String(VENDOR_DEFINED_MESSAGE_TYPE.into()),
        ),
        (
            "payload",
            dict([
                ("usagePage", XpcValue::Uint64(VIRTUALIZATION_USAGE_PAGE)),
                ("usage", XpcValue::Uint64(VIRTUALIZATION_USAGE)),
                ("version", XpcValue::Uint64(0)),
                ("data", XpcValue::Data(Bytes::from(data))),
            ]),
        ),
    ])
}

fn build_hinge_angle_request(degrees: f64) -> Result<XpcValue, HidError> {
    if !degrees.is_finite() || !(HINGE_CLOSED_DEGREES..=HINGE_OPEN_FLAT_DEGREES).contains(&degrees)
    {
        return Err(HidError::Protocol(format!(
            "hinge angle must be finite and within {HINGE_CLOSED_DEGREES}..={HINGE_OPEN_FLAT_DEGREES}; got {degrees}"
        )));
    }
    Ok(build_virtualization_request(
        HINGE_CONTROL,
        "range",
        VirtualizationValue::Double(degrees),
    ))
}

fn build_foldable_orientation_request(orientation: FoldableOrientation) -> XpcValue {
    build_virtualization_request(
        ORIENTATION_CONTROL,
        "enum",
        VirtualizationValue::String(orientation.as_picker_str()),
    )
}

fn build_send_report_request(service_id: u64, report: Bytes) -> XpcValue {
    universal_request(dict([(
        "send",
        dict([
            ("_0", XpcValue::Data(report)),
            ("_1", XpcValue::Uint64(service_id)),
        ]),
    )]))
}

fn build_create_keyboard_request(service: XpcValue) -> XpcValue {
    universal_request(dict([("createService", dict([("_0", service)]))]))
}

fn parse_direct_response(response: XpcMessage) -> Result<XpcValue, HidError> {
    let body = response
        .body
        .ok_or_else(|| HidError::Protocol("HID response is missing a body".into()))?;
    let Some(items) = body.as_dict() else {
        return Err(HidError::Protocol(
            "HID response body is not a dictionary".into(),
        ));
    };
    for key in ["error", "Error", "receivedError"] {
        if let Some(value) = items.get(key) {
            return Err(HidError::Protocol(format!(
                "HID service error: {}",
                bounded_value(value, 512)
            )));
        }
    }
    Ok(body)
}

fn bounded_value(value: &XpcValue, limit: usize) -> String {
    let text = format!("{value:?}");
    if text.len() > limit {
        format!("{}…", &text[..limit.saturating_sub(3)])
    } else {
        text
    }
}

fn keyboard_service_dictionary(
    service_id: u64,
    product: &str,
    manufacturer: &str,
    vendor_id: i64,
    product_id: i64,
) -> XpcValue {
    let pair = dict([
        ("DeviceUsage", dict([("int", XpcValue::Int64(6))])),
        ("DeviceUsagePage", dict([("int", XpcValue::Int64(1))])),
    ]);
    let storage = dict([
        (
            "Manufacturer",
            dict([("string", XpcValue::String(manufacturer.into()))]),
        ),
        (
            "Product",
            dict([("string", XpcValue::String(product.into()))]),
        ),
        ("ProductID", dict([("int", XpcValue::Int64(product_id))])),
        ("VendorID", dict([("int", XpcValue::Int64(vendor_id))])),
        ("PrimaryUsage", dict([("int", XpcValue::Int64(6))])),
        ("PrimaryUsagePage", dict([("int", XpcValue::Int64(1))])),
        (
            "DeviceUsagePairs",
            dict([("array", XpcValue::Array(vec![dict([("dictionary", pair)])]))]),
        ),
        (
            "Transport",
            dict([("string", XpcValue::String("USB".into()))]),
        ),
        (
            "ReportDescriptor",
            dict([("data", XpcValue::Data(KEYBOARD_REPORT_DESCRIPTOR.into()))]),
        ),
        (
            "UniversalControlVirtualService",
            dict([("bool", XpcValue::Bool(true))]),
        ),
        ("_ServiceID", dict([("uint", XpcValue::Uint64(service_id))])),
    ]);
    dict([
        (
            "DeviceUsagePairs",
            XpcValue::Array(vec![dict([
                ("DeviceUsage", XpcValue::Int64(6)),
                ("DeviceUsagePage", XpcValue::Int64(1)),
            ])]),
        ),
        ("PrimaryUsage", XpcValue::Uint64(6)),
        ("PrimaryUsagePage", XpcValue::Uint64(1)),
        ("Product", XpcValue::String(product.into())),
        ("ProductID", XpcValue::Int64(product_id)),
        ("VendorID", XpcValue::Int64(vendor_id)),
        ("_CoreDevice_codablePropertyStorage", storage),
        ("_ServiceID", XpcValue::Uint64(service_id)),
    ])
}

const KEYBOARD_REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25, 0x01,
    0x95, 0x08, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x01, 0x05, 0x07, 0x19, 0x00,
    0x29, 0xff, 0x15, 0x00, 0x26, 0xff, 0x00, 0x95, 0x06, 0x75, 0x08, 0x81, 0x00, 0x05, 0x08, 0x19,
    0x01, 0x29, 0x05, 0x15, 0x00, 0x25, 0x01, 0x95, 0x05, 0x75, 0x01, 0x91, 0x02, 0x95, 0x01, 0x75,
    0x03, 0x91, 0x01, 0xc0,
];

/// Checked contact lifecycle independent of XPC, useful for deterministic
/// tests and embedders that batch their own report transport.
#[derive(Debug, Clone, Default)]
pub struct TouchState {
    active_contact: Option<u32>,
}

impl TouchState {
    pub fn active_contact(&self) -> Option<u32> {
        self.active_contact
    }

    pub fn transition(&mut self, contact_id: u32, phase: TouchPhase) -> Result<(), HidError> {
        match (self.active_contact, phase) {
            (None, TouchPhase::Down) => self.active_contact = Some(contact_id),
            (Some(_), TouchPhase::Down) => {
                return Err(HidError::Protocol(
                    "a second touch contact cannot be represented by the single-contact report"
                        .into(),
                ))
            }
            (Some(active), TouchPhase::Move | TouchPhase::Up | TouchPhase::Cancel)
                if active == contact_id =>
            {
                if matches!(phase, TouchPhase::Up | TouchPhase::Cancel) {
                    self.active_contact = None;
                }
            }
            (None, TouchPhase::Move | TouchPhase::Up | TouchPhase::Cancel) => {
                return Err(HidError::Protocol(format!(
                    "touch contact {contact_id} is not active"
                )))
            }
            (Some(active), _) => {
                return Err(HidError::Protocol(format!(
                    "touch contact {contact_id} does not match active contact {active}"
                )))
            }
        }
        Ok(())
    }
}

/// Borrowed RAII touch session.  `Drop` only marks the session closed; it does
/// not perform async I/O. Call `close` when a best-effort release is required.
pub struct TouchSession<'a> {
    service: &'a mut UniversalHidServiceClient,
    service_id: u64,
    active_contact: Option<u32>,
    last_coordinate: Option<TouchCoordinate>,
    report_count: usize,
    closed: bool,
}

impl TouchSession<'_> {
    /// This is local report ownership, not a device contact-state observation.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// A successful one-way report write establishes local release ownership;
    /// the protocol supplies no separate acknowledgement from the device.
    pub fn has_active_contact(&self) -> bool {
        self.active_contact.is_some()
    }

    pub async fn touch(
        &mut self,
        contact_id: u32,
        phase: TouchPhase,
        coordinate: TouchCoordinate,
    ) -> Result<(), HidError> {
        if self.closed {
            return Err(HidError::Protocol("touch session is closed".into()));
        }
        if self.report_count >= MAX_TOUCH_REPORTS {
            return Err(HidError::Protocol(format!(
                "touch report limit {MAX_TOUCH_REPORTS} exceeded"
            )));
        }
        let mut state = TouchState {
            active_contact: self.active_contact,
        };
        state.transition(contact_id, phase)?;
        self.service
            .send_touchscreen(phase, coordinate, self.service_id, None)
            .await?;
        self.active_contact = state.active_contact;
        self.last_coordinate = Some(coordinate);
        self.report_count += 1;
        Ok(())
    }

    pub async fn close(&mut self, timeout: Duration) -> Result<(), HidError> {
        if self.closed {
            return Ok(());
        }
        let Some(contact_id) = self.active_contact else {
            self.closed = true;
            return Ok(());
        };
        let coordinate = self
            .last_coordinate
            .unwrap_or(TouchCoordinate { x: 0.0, y: 0.0 });
        let operation =
            self.service
                .send_touchscreen(TouchPhase::Cancel, coordinate, self.service_id, None);
        tokio::time::timeout(timeout, operation)
            .await
            .map_err(|error| {
                HidError::Xpc(crate::xpc::native_error(
                    std::io::ErrorKind::TimedOut,
                    "close HID touch session",
                    error,
                ))
            })??;
        self.active_contact = None;
        self.last_coordinate = None;
        let _ = contact_id;
        self.closed = true;
        Ok(())
    }
}

impl Drop for TouchSession<'_> {
    fn drop(&mut self) {
        self.closed = true;
    }
}

/// A touch session that owns its media authorization provider.
pub struct AuthorizedTouchSession<'a, P: HidMediaProvider> {
    session: TouchSession<'a>,
    media: P,
    media_closed: bool,
}

impl<P: HidMediaProvider> AuthorizedTouchSession<'_, P> {
    /// Send one raw touch transition while the media authorization is alive.
    /// This is intentionally stateless so callers that persist a contact in a
    /// longer-lived device-side session can issue `down`, `move`, and `up` from
    /// separate commands. Use [`Self::touch`] for a checked in-process
    /// contact lifecycle such as a tap or swipe.
    pub async fn send_transition(
        &mut self,
        phase: TouchPhase,
        coordinate: TouchCoordinate,
    ) -> Result<(), HidError> {
        if self.session.closed {
            return Err(HidError::Protocol("touch session is closed".into()));
        }
        if self.session.report_count >= MAX_TOUCH_REPORTS {
            return Err(HidError::Protocol(format!(
                "touch report limit {MAX_TOUCH_REPORTS} exceeded"
            )));
        }
        self.session
            .service
            .send_touchscreen(phase, coordinate, self.session.service_id, None)
            .await?;
        self.session.report_count += 1;
        self.session.last_coordinate = Some(coordinate);
        Ok(())
    }

    pub async fn send_multitouch(&mut self, contacts: &[MultiTouchPoint]) -> Result<(), HidError> {
        if self.session.closed {
            return Err(HidError::Protocol("touch session is closed".into()));
        }
        if self.session.report_count >= MAX_TOUCH_REPORTS {
            return Err(HidError::Protocol(format!(
                "touch report limit {MAX_TOUCH_REPORTS} exceeded"
            )));
        }
        self.session
            .service
            .send_multitouch(contacts, self.session.service_id, None)
            .await?;
        self.session.report_count += 1;
        Ok(())
    }

    pub async fn touch(
        &mut self,
        contact_id: u32,
        phase: TouchPhase,
        coordinate: TouchCoordinate,
    ) -> Result<(), HidError> {
        self.session.touch(contact_id, phase, coordinate).await
    }

    /// Release HID first, then stop the display stream under the same
    /// caller-supplied deadline. If release fails, the media gate remains
    /// alive so the caller can retry instead of leaving an active contact
    /// unauthenticated.
    pub async fn close(&mut self, timeout: Duration) -> Result<(), HidError> {
        if self.media_closed {
            return Ok(());
        }
        let started = tokio::time::Instant::now();
        let hid_result = self.session.close(timeout).await;
        // Keep the media authorization alive when release failed. Stopping
        // it here could leave a contact active while removing the gate
        // that allows a retry; callers can report the error and retry
        // `close` under a fresh deadline.
        hid_result?;
        let media_result = self
            .media
            .media_session()
            .stop_strict(timeout.saturating_sub(started.elapsed()), true, &[])
            .await
            .map(|_| ())
            .map_err(HidError::Media);
        if media_result.is_ok() {
            self.media_closed = true;
        }
        media_result
    }
}

impl<P: HidMediaProvider> Drop for AuthorizedTouchSession<'_, P> {
    fn drop(&mut self) {
        // Neither HID release nor media stop may block from Drop. Explicit
        // close is required when a release report is safety-critical.
    }
}

/// Borrowed keyboard session.  Its destructor never sends a report; explicit
/// `close` releases held keys under the caller's deadline.
pub struct KeyboardSession<'a> {
    service: &'a mut UniversalHidServiceClient,
    service_id: u64,
    pressed: Vec<KeyboardUsage>,
    closed: bool,
}

fn key_report_sequence(
    usage: KeyboardUsage,
    modifiers: &[KeyboardModifier],
) -> Vec<Vec<KeyboardUsage>> {
    let modifier_usages = modifiers
        .iter()
        .map(|modifier| modifier.usage())
        .collect::<Vec<_>>();
    let mut sequence = Vec::with_capacity(if modifier_usages.is_empty() { 2 } else { 3 });
    if !modifier_usages.is_empty() {
        sequence.push(modifier_usages.clone());
    }
    let mut pressed = modifier_usages;
    pressed.push(usage);
    sequence.push(pressed);
    sequence.push(Vec::new());
    sequence
}

impl KeyboardSession<'_> {
    pub async fn send_key(
        &mut self,
        usage: KeyboardUsage,
        modifiers: &[KeyboardModifier],
    ) -> Result<(), HidError> {
        if self.closed {
            return Err(HidError::Protocol("keyboard session is closed".into()));
        }
        for usages in key_report_sequence(usage, modifiers) {
            self.service
                .send_keyboard(self.service_id, &usages, None)
                .await?;
            self.pressed = usages;
        }
        Ok(())
    }

    pub async fn type_text(&mut self, text: &str) -> Result<usize, HidError> {
        if text.len() > MAX_TEXT_LENGTH {
            return Err(HidError::Protocol(format!(
                "keyboard text exceeds {MAX_TEXT_LENGTH} bytes"
            )));
        }
        let mut count = 0;
        for character in text.chars() {
            let (usage, shifted) = ascii_usage(character).ok_or_else(|| {
                HidError::Protocol(format!(
                    "unsupported keyboard character U+{:04X}",
                    character as u32
                ))
            })?;
            let modifiers = if shifted {
                &[KeyboardModifier::LeftShift][..]
            } else {
                &[]
            };
            self.send_key(usage, modifiers).await?;
            count += 1;
        }
        Ok(count)
    }

    pub async fn type_text_with_shift_lead_in(&mut self, text: &str) -> Result<usize, HidError> {
        self.type_text(text).await
    }

    pub async fn close(&mut self, timeout: Duration) -> Result<(), HidError> {
        if self.closed {
            return Ok(());
        }
        let operation = self.service.send_keyboard(self.service_id, &[], None);
        tokio::time::timeout(timeout, operation)
            .await
            .map_err(|error| {
                HidError::Xpc(crate::xpc::native_error(
                    std::io::ErrorKind::TimedOut,
                    "close HID keyboard session",
                    error,
                ))
            })??;
        self.pressed.clear();
        self.closed = true;
        Ok(())
    }
}

impl Drop for KeyboardSession<'_> {
    fn drop(&mut self) {
        self.closed = true;
    }
}

/// A keyboard session that owns its media authorization provider.
pub struct AuthorizedKeyboardSession<'a, P: HidMediaProvider> {
    session: KeyboardSession<'a>,
    media: P,
    media_closed: bool,
}

impl<P: HidMediaProvider> AuthorizedKeyboardSession<'_, P> {
    pub async fn send_key(
        &mut self,
        usage: KeyboardUsage,
        modifiers: &[KeyboardModifier],
    ) -> Result<(), HidError> {
        self.session.send_key(usage, modifiers).await
    }

    pub async fn type_text(&mut self, text: &str) -> Result<usize, HidError> {
        self.session.type_text(text).await
    }

    pub async fn type_text_with_shift_lead_in(&mut self, text: &str) -> Result<usize, HidError> {
        self.session.type_text_with_shift_lead_in(text).await
    }

    pub async fn close(&mut self, timeout: Duration) -> Result<(), HidError> {
        if self.media_closed {
            return Ok(());
        }
        let started = tokio::time::Instant::now();
        let hid_result = self.session.close(timeout).await;
        hid_result?;
        let media_result = self
            .media
            .media_session()
            .stop_strict(timeout.saturating_sub(started.elapsed()), true, &[])
            .await
            .map(|_| ())
            .map_err(HidError::Media);
        if media_result.is_ok() {
            self.media_closed = true;
        }
        media_result
    }
}

impl<P: HidMediaProvider> Drop for AuthorizedKeyboardSession<'_, P> {
    fn drop(&mut self) {
        // See AuthorizedTouchSession::drop: Drop is deliberately non-blocking.
    }
}

fn ascii_usage(character: char) -> Option<(KeyboardUsage, bool)> {
    let lower = character.to_ascii_lowercase();
    let usage = match lower {
        'a'..='z' => KeyboardUsage::new(0x04 + (lower as u8 - b'a'))?,
        '1'..='9' => KeyboardUsage::new(0x1e + (lower as u8 - b'1'))?,
        '0' => KeyboardUsage::new(0x27)?,
        '!' | '@' | '#' | '$' | '%' | '^' | '&' | '*' | '(' | ')' => {
            let unshifted = match character {
                '!' => '1',
                '@' => '2',
                '#' => '3',
                '$' => '4',
                '%' => '5',
                '^' => '6',
                '&' => '7',
                '*' => '8',
                '(' => '9',
                ')' => '0',
                _ => unreachable!(),
            };
            KeyboardUsage::new(if unshifted == '0' {
                0x27
            } else {
                0x1e + (unshifted as u8 - b'1')
            })?
        }
        '\n' => KeyboardUsage::new(0x28)?,
        '\t' => KeyboardUsage::new(0x2b)?,
        ' ' => KeyboardUsage::new(0x2c)?,
        '-' | '_' => KeyboardUsage::new(0x2d)?,
        '=' | '+' => KeyboardUsage::new(0x2e)?,
        '[' | '{' => KeyboardUsage::new(0x2f)?,
        ']' | '}' => KeyboardUsage::new(0x30)?,
        '\\' | '|' => KeyboardUsage::new(0x31)?,
        ';' | ':' => KeyboardUsage::new(0x33)?,
        '\'' | '"' => KeyboardUsage::new(0x34)?,
        '`' | '~' => KeyboardUsage::new(0x35)?,
        ',' | '<' => KeyboardUsage::new(0x36)?,
        '.' | '>' => KeyboardUsage::new(0x37)?,
        '/' | '?' => KeyboardUsage::new(0x38)?,
        _ => return None,
    };
    Some((
        usage,
        character.is_ascii_uppercase()
            || matches!(
                character,
                '!' | '@' | '#' | '$' | '%' | '^' | '&' | '*' | '(' | ')'
            )
            || matches!(
                character,
                '_' | '+' | '{' | '}' | '|' | ':' | '"' | '~' | '<' | '>' | '?'
            ),
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn media_cleanup_error_retains_original_display_and_native_io_categories() {
        let native = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        let error = super::HidError::Media(crate::display::DisplayError::Io(native));
        assert_eq!(
            crate::classify_error(&error),
            crate::ErrorClass::Disconnected
        );
        let source = std::error::Error::source(&error)
            .unwrap()
            .downcast_ref::<crate::display::DisplayError>()
            .unwrap();
        let crate::display::DisplayError::Io(native) = source else {
            panic!("original display IO error lost")
        };
        assert_eq!(native.kind(), std::io::ErrorKind::ConnectionReset);
    }
    use super::*;

    #[tokio::test]
    async fn native_close_timeouts_keep_elapsed_and_held_state_until_send_succeeds() {
        use crate::{
            classify_error,
            test_native::{connected_xpc_pair, has_source},
            ErrorClass,
        };
        use std::sync::atomic::Ordering;
        let (client, _peer, open) = connected_xpc_pair().await;
        let mut service = UniversalHidServiceClient::new(client);
        open.store(false, Ordering::SeqCst);
        let mut touch = service.touch_session(DEFAULT_TOUCHSCREEN_SERVICE_ID);
        touch.active_contact = Some(7);
        touch.last_coordinate = Some(TouchCoordinate { x: 0.3, y: 0.4 });
        let error = touch.close(Duration::from_millis(1)).await.unwrap_err();
        assert_eq!(classify_error(&error), ErrorClass::Timeout);
        assert!(has_source::<tokio::time::error::Elapsed>(&error));
        assert_eq!(touch.active_contact, Some(7));
        assert_eq!(
            touch.last_coordinate,
            Some(TouchCoordinate { x: 0.3, y: 0.4 })
        );
        assert!(!touch.closed);
        open.store(true, Ordering::SeqCst);
        touch.close(Duration::from_secs(1)).await.unwrap();
        assert!(touch.closed && touch.active_contact.is_none() && touch.last_coordinate.is_none());
        touch.close(Duration::ZERO).await.unwrap();
        drop(touch);
        let mut keyboard = service.keyboard_session(DEFAULT_KEYBOARD_SERVICE_ID);
        keyboard.pressed.push(KeyboardUsage::new(4).unwrap());
        open.store(false, Ordering::SeqCst);
        let error = keyboard.close(Duration::from_millis(1)).await.unwrap_err();
        assert_eq!(classify_error(&error), ErrorClass::Timeout);
        assert!(has_source::<tokio::time::error::Elapsed>(&error));
        assert_eq!(keyboard.pressed, [KeyboardUsage::new(4).unwrap()]);
        assert!(!keyboard.closed);
        open.store(true, Ordering::SeqCst);
        keyboard.close(Duration::from_secs(1)).await.unwrap();
        assert!(keyboard.closed && keyboard.pressed.is_empty());
        keyboard.close(Duration::ZERO).await.unwrap();
    }

    #[test]
    fn reports_match_upstream_sizes_and_offsets() {
        assert_eq!(
            build_digitizer_report(0x0102_0304, -2, Some(0x0102_0304_0506)),
            Bytes::from_static(&[
                0x13, 4, 3, 2, 1, 0xfe, 0xff, 0xff, 0xff, 0, 0, 6, 5, 4, 3, 2, 1, 0, 0,
            ])
        );
        let keyboard = build_keyboard_report(
            &[
                KeyboardUsage::new(0).unwrap(),
                KeyboardUsage::new(0xe1).unwrap(),
            ],
            Some(0x0102_0304_0506),
        );
        assert_eq!(keyboard.len(), 39);
        assert_eq!(keyboard[0], 1);
        assert_eq!(keyboard[1], 1);
        assert_eq!(keyboard[1 + 0xe1 / 8] & (1 << (0xe1 % 8)), 1 << (0xe1 % 8));
        assert_eq!(&keyboard[31..37], &[6, 5, 4, 3, 2, 1]);
        let touch =
            build_touchscreen_report(TouchPhase::Down, 0x1234, 0xabcd, Some(0x0102_0304_0506));
        assert_eq!(touch.len(), 58);
        assert_eq!(&touch[..8], &[9, 1, 5, 0xc2, 0x34, 0x12, 0xcd, 0xab]);
        assert_eq!(&touch[40..50], &[2, 0, 0, 0, 6, 5, 4, 3, 2, 1]);
    }

    #[test]
    fn normalized_coordinates_and_state_are_checked() {
        assert_eq!(TouchCoordinate::new(0.0, 1.0).unwrap().raw(), (0, 65535));
        assert!(TouchCoordinate::new(f64::NAN, 0.0).is_err());
        assert!(TouchCoordinate::new(1.1, 0.0).is_err());
        let mut state = TouchState::default();
        state.transition(7, TouchPhase::Down).unwrap();
        assert!(state.transition(8, TouchPhase::Move).is_err());
        assert!(state.transition(8, TouchPhase::Down).is_err());
        state.transition(7, TouchPhase::Up).unwrap();
        assert_eq!(state.active_contact(), None);
    }

    #[test]
    fn ascii_mapping_uses_shift_without_echoing_text() {
        assert!(!ascii_usage('a').unwrap().1);
        assert!(ascii_usage('A').unwrap().1);
        assert_eq!(ascii_usage('?').unwrap().0.value(), 0x38);
        assert!(ascii_usage('é').is_none());
    }

    #[test]
    fn keyboard_service_shape_has_exact_nested_storage() {
        let XpcValue::Dictionary(service) = keyboard_service_dictionary(9, "p", "m", 1, 2) else {
            panic!()
        };
        assert_eq!(service["_ServiceID"], XpcValue::Uint64(9));
        let storage = service["_CoreDevice_codablePropertyStorage"]
            .as_dict()
            .unwrap();
        assert_eq!(
            storage["Transport"],
            dict([("string", XpcValue::String("USB".into()))])
        );
        assert_eq!(
            storage["UniversalControlVirtualService"],
            dict([("bool", XpcValue::Bool(true))])
        );
        let XpcValue::Data(descriptor) =
            storage["ReportDescriptor"].as_dict().unwrap()["data"].clone()
        else {
            panic!()
        };
        assert_eq!(descriptor.as_ref(), KEYBOARD_REPORT_DESCRIPTOR);
        assert_eq!(
            storage["DeviceUsagePairs"],
            dict([(
                "array",
                XpcValue::Array(vec![dict([(
                    "dictionary",
                    dict([
                        ("DeviceUsage", dict([("int", XpcValue::Int64(6))])),
                        ("DeviceUsagePage", dict([("int", XpcValue::Int64(1))])),
                    ]),
                )])]),
            )])
        );
    }

    #[test]
    fn feature_and_route_guards_are_fail_closed() {
        assert!(matches!(
            ensure_common(
                CoreDeviceEnvelopeMode::Legacy,
                Some(&[BUTTON_FEATURE.to_string()]),
                BUTTON_FEATURE
            ),
            Err(HidError::LegacyUnsupported)
        ));
        assert!(matches!(
            ensure_common(
                CoreDeviceEnvelopeMode::Modern,
                Some(&["other.feature".to_string()]),
                BUTTON_FEATURE
            ),
            Err(HidError::FeatureMissing(BUTTON_FEATURE))
        ));
        let metadata = ResolvedServiceMetadata {
            resolved_service_name: format!("{UNIVERSAL_SERVICE_NAME}.shim.remote"),
            features: vec![],
        };
        assert!(matches!(
            ensure_canonical(&metadata),
            Err(HidError::ShimUnsupported(_))
        ));
    }

    #[test]
    fn direct_response_errors_are_bounded_and_unknown_shapes_rejected() {
        let response = XpcMessage {
            flags: 0,
            msg_id: 0,
            body: Some(dict([(
                "receivedError",
                XpcValue::String("bad".repeat(1000)),
            )])),
        };
        let Err(HidError::Protocol(message)) = parse_direct_response(response) else {
            panic!("expected HID service error")
        };
        assert!(message.len() <= 540);
        assert!(parse_direct_response(XpcMessage {
            flags: 0,
            msg_id: 0,
            body: None
        })
        .is_err());
        assert!(parse_direct_response(XpcMessage {
            flags: 0,
            msg_id: 0,
            body: Some(XpcValue::Null)
        })
        .is_err());
    }

    #[test]
    fn request_dictionaries_match_pmd3_wire_contract() {
        let button = build_button_request(0x0c, 0x40, ButtonState::Down);
        let button = button.as_dict().unwrap();
        assert_eq!(button["messageType"].as_str(), Some(BUTTON_MESSAGE_TYPE));
        assert_eq!(button["featureIdentifier"].as_str(), Some(BUTTON_FEATURE));
        let payload = button["payload"].as_dict().unwrap();
        assert_eq!(payload["state"], XpcValue::Uint64(1));
        assert_eq!(payload["usagePage"], XpcValue::Uint64(0x0c));
        assert_eq!(payload["usageCode"], XpcValue::Uint64(0x40));

        let send = build_send_report_request(257, Bytes::from_static(&[9, 1, 2]));
        let send = send.as_dict().unwrap();
        assert_eq!(send["messageType"].as_str(), Some(UNIVERSAL_MESSAGE_TYPE));
        assert_eq!(send["featureIdentifier"].as_str(), Some(UNIVERSAL_FEATURE));
        let send = send["payload"].as_dict().unwrap()["send"]
            .as_dict()
            .unwrap();
        assert_eq!(send["_1"], XpcValue::Uint64(257));
        assert_eq!(send["_0"], XpcValue::Data(Bytes::from_static(&[9, 1, 2])));

        let list = universal_request(dict([(
            "connectedServices",
            XpcValue::Dictionary(IndexMap::new()),
        )]));
        assert_eq!(
            list.as_dict().unwrap()["payload"].as_dict().unwrap()["connectedServices"],
            XpcValue::Dictionary(IndexMap::new())
        );
    }

    #[test]
    fn multitouch_report_matches_upstream_layout_and_rejects_invalid_contacts() {
        let ts = 0x0001_0203_0405u64;
        assert_eq!(
            build_touchscreen_report(TouchPhase::Down, 10, 20, Some(ts)),
            build_multitouch_report(&[TouchContact::new(2, TouchPhase::Down, 10, 20)], Some(ts))
                .unwrap()
        );
        assert_eq!(
            build_touchscreen_report(TouchPhase::Up, 10, 20, Some(ts)),
            build_multitouch_report(&[TouchContact::new(2, TouchPhase::Up, 10, 20)], Some(ts))
                .unwrap()
        );

        let report = build_multitouch_report(
            &[
                TouchContact::new(2, TouchPhase::Down, 0x1234, 0x5678),
                TouchContact::new(3, TouchPhase::Up, 0x9abc, 0xdef0),
            ],
            Some(ts),
        )
        .unwrap();
        assert_eq!(report.len(), 58);
        assert_eq!(&report[..3], &[0x09, 0x02, 0x05]);
        assert_eq!(&report[3..8], &[0xc2, 0x34, 0x12, 0x78, 0x56]);
        assert_eq!(&report[8..13], &[0x03, 0xbc, 0x9a, 0xf0, 0xde]);
        assert_eq!(&report[13..40], &[0u8; 27]);
        assert_eq!(
            &report[40..],
            &[2, 0, 0, 0, 5, 4, 3, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );

        let five_contacts = (0..5u8)
            .map(|i| TouchContact::new(i, TouchPhase::Down, u16::from(i), u16::from(i)))
            .collect::<Vec<_>>();
        let five_report = build_multitouch_report(&five_contacts, Some(0)).unwrap();
        assert_eq!(&five_report[..3], &[0x09, 0x05, 0x05]);
        let states = (0..5).map(|i| five_report[3 + 5 * i]).collect::<Vec<_>>();
        assert_eq!(states, vec![0xc0, 0xc1, 0xc2, 0xc3, 0xc4]);
        assert_eq!(&five_report[28..40], &[0u8; 12]);

        let empty_report = build_multitouch_report(&[], Some(0)).unwrap();
        assert_eq!(&empty_report[..3], &[0x09, 0x00, 0x05]);
        assert_eq!(&empty_report[3..40], &[0u8; 37]);

        assert_eq!(
            &build_multitouch_report(&[], Some(u64::MAX)).unwrap()[44..50],
            &[0xff; 6]
        );

        let mut six_contacts = five_contacts;
        six_contacts.push(TouchContact::new(0, TouchPhase::Down, 0, 0));
        assert!(build_multitouch_report(&six_contacts, Some(0)).is_err());
        assert!(build_multitouch_report(
            &[
                TouchContact::new(1, TouchPhase::Down, 0, 0),
                TouchContact::new(1, TouchPhase::Down, 5, 5),
            ],
            Some(0),
        )
        .is_err());
        assert!(
            build_multitouch_report(&[TouchContact::new(5, TouchPhase::Down, 0, 0)], Some(0))
                .is_err()
        );
    }

    #[tokio::test]
    async fn keyboard_shift_lead_in_and_multitouch_send_succeed() {
        assert_eq!(
            key_report_sequence(KEY_A, &[KeyboardModifier::LeftShift]),
            vec![
                vec![KEY_LEFT_SHIFT],
                vec![KEY_LEFT_SHIFT, KEY_A],
                Vec::new(),
            ]
        );
        assert_eq!(
            key_report_sequence(KEY_A, &[]),
            vec![vec![KEY_A], Vec::new()]
        );

        let (client, _peer, _open) = crate::test_native::connected_xpc_pair().await;
        let mut service = UniversalHidServiceClient::new(client);
        let points = [
            MultiTouchPoint::new(
                0,
                TouchPhase::Down,
                TouchCoordinate::new(0.25, 0.5).unwrap(),
            ),
            MultiTouchPoint::new(
                1,
                TouchPhase::Down,
                TouchCoordinate::new(0.75, 0.5).unwrap(),
            ),
        ];
        service
            .send_multitouch(&points, DEFAULT_TOUCHSCREEN_SERVICE_ID, Some(42))
            .await
            .unwrap();

        let mut keyboard = service.keyboard_session(DEFAULT_KEYBOARD_SERVICE_ID);
        assert_eq!(keyboard.type_text("A!a").await.unwrap(), 3);
        assert!(keyboard.pressed.is_empty());
        keyboard.close(Duration::from_secs(1)).await.unwrap();
    }

    fn decode_virtualization(bytes: &[u8]) -> IndexMap<String, VirtualizationDecoded> {
        assert_eq!(&bytes[..8], &VIRTUALIZATION_HEADER);
        let mut out = IndexMap::new();
        let mut off = 8usize;
        let read_entry = |off: &mut usize| -> (u8, VirtualizationDecoded) {
            assert!(*off + 4 <= bytes.len(), "truncated at {}", *off);
            let len = usize::from(bytes[*off])
                | (usize::from(bytes[*off + 1]) << 8)
                | (usize::from(bytes[*off + 2]) << 16);
            let typ = bytes[*off + 3];
            *off += 4;
            let val = match typ & !VIRTUALIZATION_LAST {
                VIRTUALIZATION_DOUBLE => {
                    let mut raw = [0u8; 8];
                    raw.copy_from_slice(&bytes[*off..*off + 8]);
                    *off += 8;
                    VirtualizationDecoded::Double(f64::from_le_bytes(raw))
                }
                VIRTUALIZATION_KEY => {
                    let s = std::str::from_utf8(&bytes[*off..*off + len - 1])
                        .unwrap()
                        .to_string();
                    *off += len;
                    VirtualizationDecoded::String(s)
                }
                VIRTUALIZATION_STRING => {
                    let s = std::str::from_utf8(&bytes[*off..*off + len])
                        .unwrap()
                        .to_string();
                    *off += len;
                    VirtualizationDecoded::String(s)
                }
                other => panic!("unexpected virtualization type 0x{other:x}"),
            };
            while *off % 4 != 0 {
                *off += 1;
            }
            (typ, val)
        };
        loop {
            let (_, key) = read_entry(&mut off);
            let (typ, value) = read_entry(&mut off);
            let VirtualizationDecoded::String(key) = key else {
                panic!("key must be string");
            };
            out.insert(key, value);
            if (typ & VIRTUALIZATION_LAST) != 0 {
                break;
            }
        }
        assert_eq!(off, bytes.len(), "trailing bytes");
        out
    }

    #[derive(Debug, PartialEq)]
    enum VirtualizationDecoded {
        Double(f64),
        String(String),
    }

    #[test]
    fn indigo_digitizer_payload_matches_wire_contract() {
        let request = build_digitizer_event_request(
            DigitizerEventType::Moved,
            TouchCoordinate::new(0.25, 0.75).unwrap(),
            Some(TouchCoordinate::new(0.5, 0.6).unwrap()),
            SwipeEdge::Right,
            2,
        )
        .unwrap();
        let dict = request.as_dict().unwrap();
        assert_eq!(dict["featureIdentifier"].as_str(), Some(DIGITIZER_FEATURE));
        assert_eq!(dict["messageType"].as_str(), Some(DIGITIZER_MESSAGE_TYPE));
        let payload = dict["payload"].as_dict().unwrap();
        let p1 = payload["pointOne"].as_dict().unwrap();
        assert_eq!(p1["x"], XpcValue::Double(0.25));
        assert_eq!(p1["y"], XpcValue::Double(0.75));
        let p2 = payload["pointTwo"].as_dict().unwrap();
        assert_eq!(p2["x"], XpcValue::Double(0.5));
        assert_eq!(p2["y"], XpcValue::Double(0.6));
        assert_eq!(payload["eventType"], XpcValue::Uint64(1));
        assert_eq!(payload["edge"], XpcValue::Uint64(4));
        assert_eq!(payload["target"], XpcValue::Uint64(2));

        let single = build_digitizer_event_request(
            DigitizerEventType::Began,
            TouchCoordinate::new(0.5, 1.0).unwrap(),
            None,
            SwipeEdge::Bottom,
            0,
        )
        .unwrap();
        let single_payload = single.as_dict().unwrap()["payload"].as_dict().unwrap();
        assert!(!single_payload.contains_key("pointTwo"));
        assert_eq!(single_payload["eventType"], XpcValue::Uint64(0));
        assert_eq!(single_payload["edge"], XpcValue::Uint64(3));
        assert_eq!(single_payload["target"], XpcValue::Uint64(0));

        assert!(build_digitizer_event_request(
            DigitizerEventType::Began,
            TouchCoordinate { x: 1.5, y: 0.0 },
            None,
            SwipeEdge::None,
            0,
        )
        .is_err());
        assert_eq!("bottom".parse::<SwipeEdge>().unwrap(), SwipeEdge::Bottom);
        assert!("diagonal".parse::<SwipeEdge>().is_err());
    }

    #[test]
    fn named_buttons_and_mute_switch_match_upstream_usages_and_holds() {
        let cases = [
            ("home", NamedButton::Home, (0x0c, 0x40), 50),
            ("lock", NamedButton::Lock, (0x0c, 0x30), 50),
            ("volume-up", NamedButton::VolumeUp, (0x0c, 0xe9), 100),
            ("volume-down", NamedButton::VolumeDown, (0x0c, 0xea), 100),
            ("siri", NamedButton::Siri, (0x0c, 0xcf), 1000),
            ("action", NamedButton::Action, (0x0b, 0x2d), 1000),
            (
                "camera-control",
                NamedButton::CameraControl,
                (0xff00, 0x66),
                250,
            ),
        ];
        for (name, button, usage, hold_ms) in cases {
            assert_eq!(name.parse::<NamedButton>().unwrap(), button);
            assert_eq!(button.usage(), usage);
            assert_eq!(button.default_hold(), Duration::from_millis(hold_ms));
        }
        assert_eq!(
            "VolumeUp".parse::<NamedButton>().unwrap(),
            NamedButton::VolumeUp
        );
        assert_eq!(
            "cameracontrol".parse::<NamedButton>().unwrap(),
            NamedButton::CameraControl
        );
        assert!("power".parse::<NamedButton>().is_err());

        for (state, wire) in [
            (MuteSwitchState::Ring, 1u64),
            (MuteSwitchState::Silent, 2u64),
        ] {
            let req = build_mute_switch_request(state);
            let dict = req.as_dict().unwrap();
            assert_eq!(dict["messageType"].as_str(), Some(BUTTON_MESSAGE_TYPE));
            assert_eq!(dict["featureIdentifier"].as_str(), Some(BUTTON_FEATURE));
            let payload = dict["payload"].as_dict().unwrap();
            assert_eq!(payload["usagePage"], XpcValue::Uint64(0x0b));
            assert_eq!(payload["usageCode"], XpcValue::Uint64(0x2e));
            assert_eq!(payload["state"], XpcValue::Uint64(wire));
        }
    }

    #[test]
    fn virtualization_kv_encoder_matches_go_ios_device_hub_captures() {
        let captured_hinge = hex::decode(
            "d3000000040000810900000870726f76696465720000000028000009636f6d2e6170706c652e5669727475616c697a6174696f6e2e5669727475616c4d616368696e657307000008736f7572636500001400000968696e67652d736c696465722d636f6e74726f6c0600000876616c75650000003f00000445aef7ffff7f66400500000874797065000000000500008972616e6765000000",
        )
        .unwrap();
        let captured_decoded = decode_virtualization(&captured_hinge);
        let Some(VirtualizationDecoded::Double(angle)) = captured_decoded.get("value") else {
            panic!("expected double angle");
        };
        let encoded_hinge = encode_virtualization_control(
            HINGE_CONTROL,
            "range",
            VirtualizationValue::Double(*angle),
        );
        assert_eq!(encoded_hinge.len(), captured_hinge.len());
        assert_eq!(decode_virtualization(&encoded_hinge), captured_decoded);

        let captured_portrait = hex::decode(
            "d3000000040000810600000876616c756500000008000009706f72747261697405000008747970650000000004000009656e756d07000008736f7572636500001a0000096f7269656e746174696f6e2d7069636b65722d636f6e74726f6c00000900000870726f76696465720000000028000089636f6d2e6170706c652e5669727475616c697a6174696f6e2e5669727475616c4d616368696e6573",
        )
        .unwrap();
        let captured_portrait_decoded = decode_virtualization(&captured_portrait);
        let encoded_portrait = encode_virtualization_control(
            ORIENTATION_CONTROL,
            "enum",
            VirtualizationValue::String("portrait"),
        );
        assert_eq!(encoded_portrait.len(), captured_portrait.len());
        assert_eq!(
            decode_virtualization(&encoded_portrait),
            captured_portrait_decoded
        );

        // Verify exact request envelope and picker strings.
        let req = build_hinge_angle_request(HingePreset::HalfOpen.degrees()).unwrap();
        let dict = req.as_dict().unwrap();
        assert_eq!(
            dict["featureIdentifier"].as_str(),
            Some(VENDOR_DEFINED_FEATURE)
        );
        assert_eq!(
            dict["messageType"].as_str(),
            Some(VENDOR_DEFINED_MESSAGE_TYPE)
        );
        let payload = dict["payload"].as_dict().unwrap();
        assert_eq!(payload["usagePage"], XpcValue::Uint64(0xff61));
        assert_eq!(payload["usage"], XpcValue::Uint64(0x5b));
        assert_eq!(payload["version"], XpcValue::Uint64(0));
        let XpcValue::Data(data) = &payload["data"] else {
            panic!("expected data payload");
        };
        let decoded = decode_virtualization(data);
        assert_eq!(
            decoded["value"],
            VirtualizationDecoded::Double(HINGE_HALF_OPEN_DEGREES)
        );

        assert!(build_hinge_angle_request(-1.0).is_err());
        assert!(build_hinge_angle_request(181.0).is_err());
        assert!(build_hinge_angle_request(f64::NAN).is_err());
        assert!(build_hinge_angle_request(f64::INFINITY).is_err());

        for (orientation, expected) in [
            (FoldableOrientation::Portrait, "portrait"),
            (FoldableOrientation::LandscapeLeft, "landscape-left"),
            (FoldableOrientation::PortraitUpsideDown, "pud"),
            (FoldableOrientation::LandscapeRight, "landscape-right"),
        ] {
            let req = build_foldable_orientation_request(orientation);
            let XpcValue::Data(data) =
                &req.as_dict().unwrap()["payload"].as_dict().unwrap()["data"]
            else {
                panic!("expected data payload");
            };
            let decoded = decode_virtualization(data);
            assert_eq!(
                decoded["source"],
                VirtualizationDecoded::String("orientation-picker-control".into())
            );
            assert_eq!(
                decoded["type"],
                VirtualizationDecoded::String("enum".into())
            );
            assert_eq!(
                decoded["value"],
                VirtualizationDecoded::String(expected.into())
            );
        }

        assert_eq!(VIRTUALIZATION_SERVICE_ID, 0x500);
        assert_eq!(
            EMPTY_VIRTUALIZATION_REPORT,
            [0x81, 0x61, 0xff, 0x5b, 0x00, 0x00]
        );
    }

    #[test]
    fn hinge_angle_in_use_matches_go_ios_orientation_rules() {
        let duo = |open: bool| {
            vec![
                DisplayPanelState {
                    is_built_in: true,
                    active: Some(!open),
                    backlight_state: Some(if !open { "activeOn" } else { "off" }.into()),
                    area: 1398.0 * 2034.0,
                },
                DisplayPanelState {
                    is_built_in: true,
                    active: Some(open),
                    backlight_state: Some(if open { "activeOn" } else { "off" }.into()),
                    area: 2853.0 * 2007.0,
                },
            ]
        };
        let open_while_set_closed = vec![
            DisplayPanelState {
                is_built_in: true,
                active: Some(false),
                backlight_state: Some("activeOn".into()),
                area: 1398.0 * 2034.0,
            },
            DisplayPanelState {
                is_built_in: true,
                active: Some(true),
                backlight_state: Some("off".into()),
                area: 2853.0 * 2007.0,
            },
        ];

        assert!(is_foldable_from_panels(&duo(true)));
        assert!(inner_display_in_use(&duo(true)));
        assert!(!inner_display_in_use(&duo(false)));
        assert!(!inner_display_in_use(&open_while_set_closed));

        assert_eq!(hinge_angle_in_use_checked(130.0, &duo(true)), (130.0, true));
        assert_eq!(hinge_angle_in_use_checked(0.05, &duo(true)), (180.0, false));
        assert_eq!(hinge_angle_in_use_checked(90.0, &duo(true)), (180.0, false));
        assert_eq!(hinge_angle_in_use_checked(0.05, &duo(false)), (0.05, true));
        assert_eq!(hinge_angle_in_use_checked(-0.06, &duo(false)), (0.0, true));
        assert_eq!(hinge_angle_in_use_checked(45.0, &duo(false)), (45.0, true));
        assert_eq!(hinge_angle_in_use_checked(180.0, &duo(false)), (0.0, false));
        assert_eq!(hinge_angle_in_use(0.0, &open_while_set_closed), 0.0);

        let info = dict([(
            "displays",
            XpcValue::Array(vec![
                dict([
                    ("external", XpcValue::Bool(false)),
                    ("active", XpcValue::Bool(false)),
                    ("backlightState", XpcValue::String("off".into())),
                    (
                        "bounds",
                        XpcValue::Array(vec![
                            XpcValue::Array(vec![XpcValue::Double(0.0), XpcValue::Double(0.0)]),
                            XpcValue::Array(vec![XpcValue::Uint64(1398), XpcValue::Uint64(2034)]),
                        ]),
                    ),
                ]),
                dict([
                    ("external", XpcValue::Bool(false)),
                    ("active", XpcValue::Bool(true)),
                    ("backlightState", XpcValue::String("activeOn".into())),
                    (
                        "bounds",
                        XpcValue::Array(vec![
                            XpcValue::Array(vec![XpcValue::Double(0.0), XpcValue::Double(0.0)]),
                            XpcValue::Array(vec![
                                XpcValue::Double(2853.0),
                                XpcValue::Double(2007.0),
                            ]),
                        ]),
                    ),
                ]),
                dict([("external", XpcValue::Bool(true))]),
            ]),
        )]);
        let parsed = display_panel_states_from_info(&info);
        assert_eq!(parsed.len(), 3);
        assert!(is_foldable_from_panels(&parsed));
        assert!(inner_display_in_use(&parsed));
    }

    #[test]
    fn touchscreen_service_id_and_multi_drag_sampling_work() {
        let response = dict([(
            "connectedServices",
            XpcValue::Array(vec![
                dict([
                    ("displayUUID", XpcValue::String("cover-uuid".into())),
                    ("_ServiceID", XpcValue::Uint64(257)),
                ]),
                dict([
                    ("displayUUID", XpcValue::String("inner-uuid".into())),
                    ("_ServiceID", XpcValue::Int64(258)),
                ]),
            ]),
        )]);
        assert_eq!(find_touchscreen_service_id(&response, "cover-uuid"), 257);
        assert_eq!(find_touchscreen_service_id(&response, "inner-uuid"), 258);
        assert_eq!(
            find_touchscreen_service_id(&response, "missing-uuid"),
            DEFAULT_TOUCHSCREEN_SERVICE_ID
        );

        let tracks = vec![
            vec![
                TouchCoordinate::new(0.0, 0.5).unwrap(),
                TouchCoordinate::new(1.0, 0.5).unwrap(),
            ],
            vec![
                TouchCoordinate::new(0.5, 0.2).unwrap(),
                TouchCoordinate::new(0.5, 0.4).unwrap(),
                TouchCoordinate::new(0.5, 0.8).unwrap(),
            ],
        ];
        let mid = sample_tracks_frame(&tracks, 0.5, TouchPhase::Move).unwrap();
        assert_eq!(mid.len(), 2);
        assert_eq!(mid[0].identity, 0);
        assert_eq!(mid[0].coordinate, TouchCoordinate { x: 0.5, y: 0.5 });
        assert_eq!(mid[1].identity, 1);
        assert_eq!(mid[1].coordinate, TouchCoordinate { x: 0.5, y: 0.4 });
    }
}
