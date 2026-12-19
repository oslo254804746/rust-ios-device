//! Unified high-level API for iOS device interaction.
//!
//! This crate ties together device discovery, pairing, tunneling, and service access
//! into a single ergonomic API. It is the recommended entry point for library consumers.
//!
//! Key types:
//! - [`ConnectedDevice`] - connected device handle with service access
//! - [`discovery`] - USB and network device discovery
//! - [`TunnelManager`] and [`TunMode`] - CoreDevice tunnel lifecycle helpers
//! - [`XpcValue`] - RemoteXPC value model for iOS 17+ services
//! - [`XpcClient`] - RemoteXPC client, available when the `tunnel` feature is enabled
//!
//! Service implementations are feature gated under [`services`]. The grouped feature flags
//! are intended for common consumers:
//!
//! - `classic` enables lockdown-era services such as AFC, syslog, screenshots, and profiles.
//! - `developer` enables DTX/Instruments, testmanager, debugserver, WebInspector, and related tools.
//! - `ios17` enables CoreDevice/RSD services, mDNS discovery, and userspace tunnel support.
//! - `management` enables restore, preboard, companion, arbitration, and device management helpers.
//! - `full` enables the broad CLI surface.
//!
//! CoreDevice service availability is discovered from the device's RSD directory at runtime.
//! Do not infer support from ProductVersion alone; newer devices can expose the tunnel and
//! RSD while omitting a specific feature service such as fileservice.
//!
//! Internal transport modules are not part of the public API. Use top-level
//! re-exports for supported types. Low-level transport/client re-exports, such as
//! [`MuxClient`], are advanced interfaces intended for tooling and diagnostics;
//! prefer the high-level device and service APIs unless you need protocol-level
//! control.
//!
//! ```
//! use ios_core::{default_pair_record_path, LockdownClient, LockdownError, PairRecord};
//! use ios_core::{archive_string, NsUrl, XcTestConfiguration, XctCapabilities};
//! use ios_core::{TunMode, TunnelError, TunnelHandle, TunnelInfo, TunnelManager};
//! ```
//!
//! Remote pairing requires both `tunnel` and `mdns` (or `coredevice-base`):
//!
//! ```
//! # #[cfg(all(feature = "tunnel", feature = "mdns"))]
//! use ios_core::{pair_new_device, PairedCredentials, PairingTransportError};
//! ```
//!
//! ```compile_fail
//! use ios_core::proto::nskeyedarchiver_encode::archive_string;
//! ```
//!
//! ```compile_fail
//! use ios_core::lockdown::PairRecord;
//! ```
//!
//! ```compile_fail
//! use ios_core::pairing_transport::UNTRUSTED_SERVICE_NAME;
//! ```
//!
//! ```compile_fail
//! use ios_core::tunnel::TunMode;
//! ```
//!
//! ```compile_fail
//! use ios_core::xpc::RsdHandshake;
//! ```

pub mod credentials;
/// Device connection orchestration and service access helpers.
pub mod device;
/// USB and network discovery helpers.
pub mod discovery;
/// Shared high-level error type.
pub mod error;
/// Atomic file replacement with the correct Windows contract.
pub mod fs_replace;
pub(crate) mod lockdown;
pub(crate) mod mux;
#[cfg(all(feature = "tunnel", feature = "mdns"))]
pub(crate) mod pairing_transport;
/// Explicit policies for ordinary plist JSON results.
pub mod plist_json;
pub(crate) mod proto;
#[cfg(feature = "tunnel")]
pub(crate) mod psk_tls;
/// Diagnostic display policy for sensitive identifiers.
pub mod redaction;
/// Owner-only persistence for files containing private-key material.
pub mod secret_file;
pub mod services;
/// Bounded ownership and cancellation for finite existing-trust operations.
pub mod session;
pub(crate) mod staged_file;
#[cfg(test)]
pub(crate) mod test_native;
#[cfg(test)]
pub(crate) mod test_util;
pub(crate) mod tunnel;
pub(crate) mod xpc;

pub use credentials::{PersistedCredentials, RemotePairingRecord};
#[cfg(feature = "mdns")]
pub use device::discover_paired_mobdev2_devices;
#[cfg(feature = "mobileactivation")]
pub use device::DeactivationFallbackError;
pub use device::{
    connect_direct_usb_tunnel, connect_direct_usb_tunnel_with_owner, connect_mobdev2_host,
    connect_remote_pairing_host, connect_remote_pairing_tunnel,
    connect_remote_pairing_tunnel_with_owner, connect_tcp_lockdown_tunnel,
    connect_tcp_lockdown_tunnel_with_owner, connect_with_owner, ConnectOptions, ConnectedDevice,
    InitialRsdProbe, InitialRsdProbeSkipReason, InitialRsdProbeState, InternationalConfiguration,
    PairedMobdev2Device, RemoteConnectConfig, ServiceStream, TunnelOwner, TunnelReservation,
    TunnelReservationOwner,
};
#[cfg(feature = "tunnel")]
pub use device::{
    connect_direct_usb_tunnel_owned_with_owner, connect_owned_with_owner,
    connect_remote_pairing_tunnel_owned_with_owner, connect_tcp_lockdown_tunnel_owned_with_owner,
    observe_existing_rsd, ExistingRsdObservation, ExistingRsdProbeError, ExistingRsdRoute,
    ExistingRsdService, ExistingRsdServiceEvidence, OwnedConnectedDevice,
};
#[cfg(feature = "tunnel-private-ip")]
pub use device::{
    prepare_direct_usb_tunnel_owned_with_owner_at, prepare_owned_with_owner_at,
    prepare_remote_pairing_tunnel_owned_with_owner_at,
    prepare_tcp_lockdown_tunnel_owned_with_owner_at, PreparedConnectedDevice,
};
#[cfg(feature = "mdns")]
pub use discovery::{
    browse_mobdev2, browse_remotepairing, browse_remotepairing_manual,
    dedupe_and_sort_manual_pairing_services, BonjourService, MdnsDevice,
    REMOTEPAIRING_MANUAL_PAIRING_SERVICE,
};
pub use discovery::{DeviceEvent, DeviceInfo};
pub use error::{classify_error, CoreError, ErrorClass, OperationCancelled};
pub use flate2;
#[cfg(any(feature = "tunnel", feature = "supervised-pair"))]
pub use lockdown::pair_classic;
pub use lockdown::{
    build_classic_pair_request, build_cu_encrypted_request, build_cu_pairing_create_request,
    build_pair_cu_payload, derive_cu_direction_key, save_lockdown_pair_record,
    PairedLockdownRecord,
};
pub use lockdown::{
    default_pair_record_path, handshake_only_service_tls, load_pair_record_escrow_bag,
    recv_lockdown, send_lockdown, start_lockdown_session, start_service,
    start_service_preserving_errors, strip_service_tls, wrap_service_tls,
    wrap_service_tls_with_server_name, GetValueRequest, GetValueResponse, LockdownClient,
    LockdownError, LockdownResponseError, PairRecord, PairRecordError, QueryTypeRequest,
    QueryTypeResponse, RemoveValueRequest, ServiceInfo, SetValueRequest, StartServiceRequest,
    StartServiceResponse, StartSessionRequest, StartSessionResponse, StopSessionRequest,
    ValueOperationResponse, CORE_DEVICE_PROXY, LOCKDOWN_PORT,
};
#[cfg(feature = "tunnel")]
pub use lockdown::{pair_cu, pair_cu_with_pin_provider};
#[cfg(feature = "supervised-pair")]
pub use lockdown::{pair_supervised, save_pair_record, FullPairRecord};
pub use mux::{
    probe_listening_ports, probe_listening_ports_at, probe_listening_ports_with_concurrency,
    MuxClient, MuxError, DEFAULT_PORT_PROBE_CONCURRENCY,
};
#[cfg(all(feature = "tunnel", feature = "mdns"))]
pub use pairing_transport::{
    pair_manual_pairing_host, pair_manual_pairing_host_with_pin_provider, pair_new_device,
    PairedCredentials, PairingTransportError, MANUAL_PAIRING_DEFAULT_PORT,
};
pub use proto::nskeyedarchiver_encode::{
    archive_array, archive_bool, archive_data, archive_dict, archive_float, archive_int,
    archive_nsurl, archive_null, archive_string, archive_uuid, archive_xct_capabilities,
    archive_xctest_configuration, NsUrl, XcTestConfiguration, XctCapabilities,
};
#[cfg(feature = "accessibility_audit")]
pub use services::accessibility_audit;
#[cfg(feature = "afc")]
pub use services::afc;
#[cfg(feature = "amfi")]
pub use services::amfi;
#[cfg(feature = "apps")]
pub use services::apps;
#[cfg(feature = "arbitration")]
pub use services::arbitration;
#[cfg(feature = "btlogger")]
pub use services::bt_packet_logger;
#[cfg(feature = "companion")]
pub use services::companion;
#[cfg(feature = "configuration")]
pub use services::configuration;
#[cfg(feature = "crashreport")]
pub use services::crashreport;
#[cfg(feature = "cryptex")]
pub use services::cryptex;
#[cfg(feature = "debugserver")]
pub use services::debugserver;
#[cfg(feature = "deviceinfo")]
pub use services::deviceinfo;
#[cfg(feature = "diagnostics")]
pub use services::diagnostics;
#[cfg(feature = "diagnosticsservice")]
pub use services::diagnosticsservice;
#[cfg(feature = "display")]
pub use services::display;
#[cfg(feature = "dproxy")]
pub use services::dproxy;
#[cfg(feature = "dtx")]
pub use services::dtx;
#[cfg(feature = "fetchsymbols")]
pub use services::fetchsymbols;
#[cfg(feature = "file_relay")]
pub use services::file_relay;
#[cfg(feature = "fileservice")]
pub use services::fileservice;
#[cfg(feature = "heartbeat")]
pub use services::heartbeat;
#[cfg(feature = "hid")]
pub use services::hid;
#[cfg(feature = "iconservice")]
pub use services::iconservice;
#[cfg(feature = "iconservice")]
pub use services::iconservice as icon_service;
#[cfg(feature = "idam")]
pub use services::idam;
#[cfg(feature = "imagemounter")]
pub use services::imagemounter;
#[cfg(feature = "installcoordination")]
pub use services::installcoordination;
#[cfg(feature = "instruments")]
pub use services::instruments;
#[cfg(feature = "mcinstall")]
pub use services::mcinstall;
#[cfg(feature = "misagent")]
pub use services::misagent;
#[cfg(feature = "mobileactivation")]
pub use services::mobileactivation;
#[cfg(feature = "notificationproxy")]
pub use services::notificationproxy;
#[cfg(feature = "orientation")]
pub use services::orientation;
#[cfg(feature = "ostrace")]
pub use services::ostrace;
#[cfg(feature = "pasteboard")]
pub use services::pasteboard;
#[cfg(feature = "pcap")]
pub use services::pcap;
#[cfg(feature = "power_assertion")]
pub use services::power_assertion;
#[cfg(feature = "preboard")]
pub use services::preboard;
#[cfg(feature = "prepare")]
pub use services::prepare;
#[cfg(feature = "restore")]
pub use services::restore;
#[cfg(feature = "screencapture")]
pub use services::screencapture;
#[cfg(feature = "screencapture")]
pub use services::screencapture as screen_capture;
#[cfg(feature = "screenshot")]
pub use services::screenshot;
#[cfg(feature = "springboard")]
pub use services::springboard;
#[cfg(feature = "syslog")]
pub use services::syslog;
#[cfg(feature = "testmanager")]
pub use services::testmanager;
#[cfg(feature = "testmanager")]
pub use services::testmanager::workflow::{
    RunXcTestPlan, RunXcTestPlanBuilder, RunXcTestPlanError,
};
#[cfg(feature = "webinspector")]
pub use services::webinspector;
pub use services::{backup2, device_link, simlocation};
#[cfg(feature = "tunnel")]
pub use tunnel::forward::ForwardReaderCleanup;
#[cfg(feature = "tunnel-userspace")]
pub use tunnel::tun::userspace::UserspaceTunDevice;
#[cfg(feature = "tunnel-userspace")]
pub use tunnel::tun::userspace::LOCAL_PROXY_CONNECT_ACK as USERSPACE_PROXY_CONNECT_ACK;
#[cfg(feature = "tunnel-private-ip")]
pub use tunnel::TunnelShutdownFailure;
pub use tunnel::{
    build_icmpv6_echo_request, TunMode, TunnelError, TunnelHandle, TunnelInfo, TunnelManager,
    UserspaceNudgeWatchdog, ICMPV6_ECHO_PACKET_LEN, USERSPACE_NUDGE_DELAY,
};
#[cfg(feature = "tunnel-private-ip")]
pub use tunnel::{PhaseCleanup, PhaseFailure};
#[cfg(feature = "tunnel")]
pub use xpc::client::XpcClient;
#[cfg(feature = "tunnel")]
pub use xpc::h2_raw::{H2Error, H2Framer};
pub use xpc::message::flags as xpc_message_flags;
pub use xpc::message::{
    decode_message as decode_xpc_message, encode_message as encode_xpc_message, XpcMessage,
    XpcValue,
};
#[cfg(feature = "tunnel")]
pub use xpc::rsd::{
    owned_handshake_on_framer, OwnedRsdHandshake, OwnedRsdService, OwnedRsdServices,
};
pub use xpc::rsd::{RsdFeatureEvidence, RsdHandshake, ServiceDescriptor, RSD_PORT};
pub use xpc::XpcError;

#[doc(hidden)]
pub mod test_support {
    #[cfg(feature = "test-tunnel")]
    pub use crate::device::prepare_scripted_tunnel_stream_at;
    #[cfg(feature = "test-tunnel")]
    pub use crate::device::{scripted_tunnel_peer, ScriptedTunnelConnection, ScriptedTunnelReport};
    #[cfg(feature = "tunnel")]
    pub use crate::xpc::h2_raw::{H2Framer, H2_PREFACE};
    pub use crate::xpc::message::{decode_message, encode_message, flags, XpcMessage};
    #[cfg(feature = "tunnel")]
    pub use crate::xpc::rsd::{handshake_on_framer, initialize_xpc_connection_on_framer};
}

/// List all currently connected iOS devices (via usbmuxd).
pub async fn list_devices() -> Result<Vec<DeviceInfo>, CoreError> {
    discovery::list_devices().await
}

/// Watch for usbmux attach/detach events through the reusable ios-core discovery layer.
pub async fn watch_devices(
) -> Result<impl futures_core::Stream<Item = Result<DeviceEvent, CoreError>>, CoreError> {
    discovery::watch_devices().await
}

/// Connect to an iOS device by UDID and optionally establish a CDTunnel.
pub async fn connect(udid: &str, opts: ConnectOptions) -> Result<ConnectedDevice, CoreError> {
    device::connect(udid, opts).await
}

/// Discover iOS 17+ devices on the local network via mDNS.
///
/// Returns a stream of devices with their IPv6 address and RSD port.
/// Use [`connect`] to establish a session and inspect the RSD service list.
#[cfg(feature = "mdns")]
pub async fn discover_mdns() -> Result<impl futures_core::Stream<Item = MdnsDevice>, CoreError> {
    discovery::discover_mdns().await
}

#[cfg(test)]
mod plist_contract;
