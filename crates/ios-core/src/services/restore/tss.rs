//! Peripheral TSS batch signing from device-generated preflight requests.

use std::collections::HashMap;
use std::io::Write;
use std::time::Duration;

use super::error_mapping::{native_error, native_http};
use super::RestoreError;
use crate::xpc::XpcValue;

mod batch;
pub use batch::{TssBatchFailure, TssBatchFailureKind, TssBatchOutcome, TssBatchPhase};

#[cfg(test)]
mod batch_contract_tests;
#[cfg(test)]
mod native_source_contract_tests;

const TSS_URL: &str = "https://gs.apple.com/TSS/controller?action=2";
/// Upstream libauthinstall version string copied into `@VersionInfo`.
pub const TSS_CLIENT_VERSION_STRING: &str = "libauthinstall-1104.0.9";
const MAX_TSS_RESPONSE: usize = 16 * 1024 * 1024;
const MAX_TSS_REQUEST: usize = 4 * 1024 * 1024;

/// Build identity properties Apple's host copies into an AP ticket request
/// whenever the identity carries them (`_AMAuthInstallBundlePopulateManifestProperties`).
pub const AP_MANIFEST_PROPERTIES: &[&str] = &[
    "Ap,CurrentOSSecurityVersion",
    "Ap,EnableGroundhog",
    "Ap,EngineeringUseOnlyUnit",
    "Ap,EphemeralDataMode",
    "Ap,InternalUseOnlySW",
    "Ap,InternalUseOnlyUnit",
    "Ap,MinimumOSSecurityVersion",
    "Ap,RestoreSecurityOverrides0",
    "Ap,RestoreSecurityOverrides1",
    "Ap,RestoreSecurityOverrides2",
    "Ap,RestoreSecurityOverrides3",
    "Ap,SoftwareUpdateDeviceID",
    "Ap,UniqueTagList",
    "x86,OSLongVersion",
];

const AP_IMG4_COPY_KEYS: &[&str] = &[
    "Ap,OSEnvironment",
    "Ap,OSLongVersion",
    "Ap,SDKPlatform",
    "PearlCertificationRootPub",
    "NeRDEpoch",
    "ApSikaFuse",
    "Ap,SikaFuse",
    "Ap,OSReleaseType",
    "Ap,ProductType",
    "Ap,Target",
    "Ap,TargetType",
    "AllowNeRDBoot",
    "Ap,ProductMarketingVersion",
    "Ap,Timestamp",
    "UniqueBuildID",
];

const AP_SKIPPED_MANIFEST_KEYS: &[&str] = &[
    "BasebandFirmware",
    "SE,UpdatePayload",
    "BaseSystem",
    "Diags",
    "Ap,ExclaveOS",
];

/// Device and signing options used to construct a full AP IMG4 TSS request.
#[derive(Clone)]
pub struct ApTssParams {
    pub ecid: u64,
    pub board_id: Option<u64>,
    pub chip_id: Option<u64>,
    pub security_domain: Option<u64>,
    pub ap_nonce: Option<Vec<u8>>,
    pub sep_nonce: Option<Vec<u8>>,
    pub production_mode: bool,
    pub security_mode: bool,
    pub supports_img4: bool,
    pub uid_mode: Option<bool>,
    pub os_environment: Option<plist::Value>,
    pub request_bb_ticket: bool,
    pub only_fw_components: bool,
    pub demotion_policy: Option<plist::Value>,
    pub in_rom_dfu: Option<bool>,
    pub host_platform_info: String,
    pub extra_overrides: plist::Dictionary,
}

impl Default for ApTssParams {
    fn default() -> Self {
        Self {
            ecid: 0,
            board_id: None,
            chip_id: None,
            security_domain: None,
            ap_nonce: None,
            sep_nonce: None,
            production_mode: true,
            security_mode: true,
            supports_img4: true,
            uid_mode: None,
            os_environment: None,
            request_bb_ticket: false,
            only_fw_components: false,
            demotion_policy: None,
            in_rom_dfu: None,
            host_platform_info: "mac".to_string(),
            extra_overrides: plist::Dictionary::new(),
        }
    }
}

impl std::fmt::Debug for ApTssParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApTssParams")
            .field("ecid", &"<redacted>")
            .field("board_id", &self.board_id)
            .field("chip_id", &self.chip_id)
            .field("security_domain", &self.security_domain)
            .field("has_ap_nonce", &self.ap_nonce.is_some())
            .field("has_sep_nonce", &self.sep_nonce.is_some())
            .field("production_mode", &self.production_mode)
            .field("security_mode", &self.security_mode)
            .field("supports_img4", &self.supports_img4)
            .field("uid_mode", &self.uid_mode)
            .field("has_os_environment", &self.os_environment.is_some())
            .field("request_bb_ticket", &self.request_bb_ticket)
            .field("only_fw_components", &self.only_fw_components)
            .field("host_platform_info", &self.host_platform_info)
            .field("extra_override_count", &self.extra_overrides.len())
            .finish_non_exhaustive()
    }
}

/// Build a full AP TSS signing request dictionary from an IPSW `BuildIdentity`
/// and device parameters, honoring `Info.RestoreRequestRules`,
/// `Info.RequestManifestProperties`, and Apple host manifest properties.
pub fn build_ap_tss_request(
    identity: &plist::Dictionary,
    params: &ApTssParams,
) -> Result<plist::Dictionary, RestoreError> {
    let manifest = identity
        .get("Manifest")
        .and_then(plist::Value::as_dictionary)
        .ok_or_else(|| {
            RestoreError::Protocol("BuildIdentity missing Manifest dictionary".into())
        })?;
    let info = identity.get("Info").and_then(plist::Value::as_dictionary);

    let board_id = params
        .board_id
        .or_else(|| plist_u64(identity, "ApBoardID"))
        .ok_or_else(|| RestoreError::Protocol("missing ApBoardID for AP TSS request".into()))?;
    let chip_id = params
        .chip_id
        .or_else(|| plist_u64(identity, "ApChipID"))
        .ok_or_else(|| RestoreError::Protocol("missing ApChipID for AP TSS request".into()))?;
    let security_domain = params
        .security_domain
        .or_else(|| plist_u64(identity, "ApSecurityDomain"));

    let mut request = plist::Dictionary::new();
    request.insert(
        "@HostPlatformInfo".into(),
        plist::Value::String(params.host_platform_info.clone()),
    );
    request.insert(
        "@VersionInfo".into(),
        plist::Value::String(TSS_CLIENT_VERSION_STRING.into()),
    );
    request.insert(
        "@UUID".into(),
        plist::Value::String(uuid::Uuid::new_v4().to_string().to_uppercase()),
    );
    request.insert("ApBoardID".into(), plist::Value::Integer(board_id.into()));
    request.insert("ApChipID".into(), plist::Value::Integer(chip_id.into()));
    request.insert("ApECID".into(), plist::Value::Integer(params.ecid.into()));
    if let Some(domain) = security_domain {
        request.insert(
            "ApSecurityDomain".into(),
            plist::Value::Integer(domain.into()),
        );
    }
    request.insert(
        "ApProductionMode".into(),
        plist::Value::Boolean(params.production_mode),
    );
    request.insert(
        "ApSecurityMode".into(),
        plist::Value::Boolean(params.security_mode),
    );

    if let Some(ap_nonce) = params.ap_nonce.as_ref().filter(|n| !n.is_empty()) {
        request.insert("ApNonce".into(), plist::Value::Data(ap_nonce.clone()));
    }
    if let Some(sep_nonce) = params.sep_nonce.as_ref().filter(|n| !n.is_empty()) {
        request.insert("SepNonce".into(), plist::Value::Data(sep_nonce.clone()));
    }

    if params.supports_img4 {
        request.insert("@ApImg4Ticket".into(), plist::Value::Boolean(true));
    } else {
        request.insert("@APTicket".into(), plist::Value::Boolean(true));
    }
    if params.request_bb_ticket {
        request.insert("@BBTicket".into(), plist::Value::Boolean(true));
    }

    for &key in AP_IMG4_COPY_KEYS
        .iter()
        .chain(AP_MANIFEST_PROPERTIES.iter())
    {
        if let Some(value) = identity.get(key) {
            let dst_key = if key == "ApSikaFuse" {
                "Ap,SikaFuse"
            } else {
                key
            };
            if !request.contains_key(dst_key) {
                request.insert(dst_key.into(), normalize_hex_int(value));
            }
        }
    }
    if let Some(os_env) = &params.os_environment {
        request.insert("Ap,OSEnvironment".into(), os_env.clone());
    }
    if request.contains_key("NeRDEpoch") && !request.contains_key("PermitNeRDPivot") {
        request.insert("PermitNeRDPivot".into(), plist::Value::Data(Vec::new()));
    }
    if let Some(uid_mode) = params.uid_mode {
        request.insert("UID_MODE".into(), plist::Value::Boolean(uid_mode));
    }
    if info
        .and_then(|d| d.get("RequiresUIDMode"))
        .and_then(plist::Value::as_boolean)
        == Some(true)
    {
        request.insert("UID_MODE".into(), plist::Value::Boolean(false));
        request.insert("Ap,SikaFuse".into(), plist::Value::Integer(0u64.into()));
    }

    for (key, raw_entry) in manifest {
        if AP_SKIPPED_MANIFEST_KEYS.contains(&key.as_str()) || key.starts_with("Cryptex1,") {
            continue;
        }
        let Some(entry_dict) = raw_entry.as_dictionary() else {
            continue;
        };
        let Some(entry_info) = entry_dict.get("Info").and_then(plist::Value::as_dictionary) else {
            continue;
        };
        if params.supports_img4 && !entry_info.contains_key("RestoreRequestRules") {
            continue;
        }
        if params.only_fw_components
            && (entry_dict.get("Trusted").and_then(plist::Value::as_boolean) != Some(true)
                || !is_fw_payload(entry_info))
        {
            continue;
        }
        if entry_info.get("IsFTAB").and_then(plist::Value::as_boolean) == Some(true) {
            continue;
        }

        let mut tss_entry = entry_dict.clone();
        tss_entry.remove("Info");

        if let Some(rules) = entry_info
            .get("RestoreRequestRules")
            .and_then(plist::Value::as_array)
        {
            if !rules.is_empty() {
                apply_restore_request_rules(&mut tss_entry, params, rules);
            }
        }

        if entry_dict.get("Trusted").and_then(plist::Value::as_boolean) == Some(true)
            && !tss_entry.contains_key("Digest")
        {
            tss_entry.insert("Digest".into(), plist::Value::Data(Vec::new()));
        }

        request.insert(key.clone(), plist::Value::Dictionary(tss_entry));
    }

    if let Some(info_dict) = info {
        if let Some(props) = info_dict
            .get("RequestManifestProperties")
            .and_then(plist::Value::as_array)
        {
            for prop in props {
                let Some(name) = prop.as_string() else {
                    continue;
                };
                if request.contains_key(name) {
                    continue;
                }
                if let Some(value) = identity.get(name).or_else(|| info_dict.get(name)) {
                    request.insert(name.into(), normalize_hex_int(value));
                }
            }
        }
    }

    for (key, value) in &params.extra_overrides {
        request.insert(key.clone(), value.clone());
    }

    Ok(request)
}

fn is_fw_payload(info: &plist::Dictionary) -> bool {
    const FLAGS: &[&str] = &[
        "IsFirmwarePayload",
        "IsSecondaryFirmwarePayload",
        "IsFUDFirmware",
        "IsLoadedByiBoot",
        "IsEarlyAccessFirmware",
        "IsiBootEANFirmware",
        "IsiBootNonEssentialFirmware",
    ];
    FLAGS
        .iter()
        .any(|flag| info.get(flag).and_then(plist::Value::as_boolean) == Some(true))
}

fn apply_restore_request_rules(
    tss_entry: &mut plist::Dictionary,
    params: &ApTssParams,
    rules: &[plist::Value],
) {
    for rule in rules {
        let Some(rule_dict) = rule.as_dictionary() else {
            continue;
        };
        let Some(conditions) = rule_dict
            .get("Conditions")
            .and_then(plist::Value::as_dictionary)
        else {
            continue;
        };
        let Some(actions) = rule_dict
            .get("Actions")
            .and_then(plist::Value::as_dictionary)
        else {
            continue;
        };

        let mut fulfilled = true;
        for (cond_key, expected) in conditions {
            let actual = match cond_key.as_str() {
                "ApRawProductionMode" | "ApCurrentProductionMode" => {
                    Some(plist::Value::Boolean(params.production_mode))
                }
                "ApRawSecurityMode" => Some(plist::Value::Boolean(params.security_mode)),
                "ApRequiresImage4" => Some(plist::Value::Boolean(params.supports_img4)),
                "ApDemotionPolicyOverride" => params.demotion_policy.clone(),
                "ApInRomDFU" => params.in_rom_dfu.map(plist::Value::Boolean),
                _ => None,
            };
            let matches = match actual {
                Some(ref value) => plist_rule_value_eq(value, expected),
                None => false,
            };
            if !matches {
                fulfilled = false;
                break;
            }
        }
        if !fulfilled {
            continue;
        }
        for (action_key, action_value) in actions {
            if let plist::Value::Integer(num) = action_value {
                if num.as_unsigned() == Some(255) {
                    continue;
                }
            }
            tss_entry.insert(action_key.clone(), action_value.clone());
        }
    }
}

fn plist_rule_value_eq(actual: &plist::Value, expected: &plist::Value) -> bool {
    match (actual, expected) {
        (plist::Value::Boolean(a), plist::Value::Boolean(b)) => a == b,
        (plist::Value::Boolean(a), plist::Value::Integer(b)) => {
            b.as_unsigned().map(|v| v != 0) == Some(*a)
        }
        (plist::Value::Integer(a), plist::Value::Boolean(b)) => {
            a.as_unsigned().map(|v| v != 0) == Some(*b)
        }
        _ => actual == expected,
    }
}

fn plist_u64(dict: &plist::Dictionary, key: &str) -> Option<u64> {
    match dict.get(key)? {
        plist::Value::Integer(value) => value.as_unsigned(),
        plist::Value::String(value) => {
            let value = value.trim();
            if let Some(hex) = value
                .strip_prefix("0x")
                .or_else(|| value.strip_prefix("0X"))
            {
                u64::from_str_radix(hex, 16).ok()
            } else {
                value.parse().ok()
            }
        }
        _ => None,
    }
}

fn normalize_hex_int(value: &plist::Value) -> plist::Value {
    if let Some(s) = value.as_string() {
        let trimmed = s.trim();
        if let Some(hex) = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
        {
            if let Ok(parsed) = u64::from_str_radix(hex, 16) {
                return plist::Value::Integer(parsed.into());
            }
        }
    }
    value.clone()
}

/// One updater's complete signing request and expected ticket.
#[derive(Clone)]
pub struct TssRider {
    pub updater: String,
    pub ticket_key: String,
    pub nonce: Vec<u8>,
    pub request: plist::Dictionary,
}

/// A ticket held only while the corresponding runtime nonce still matches.
#[derive(Clone)]
pub struct PrefetchedTicket {
    pub updater: String,
    pub ticket_key: String,
    pub nonce: Vec<u8>,
    pub ticket: Vec<u8>,
}

impl PrefetchedTicket {
    /// Return the ticket for an exact runtime nonce match.
    pub fn for_nonce(&self, runtime_nonce: &[u8]) -> Option<&[u8]> {
        (self.nonce == runtime_nonce).then_some(self.ticket.as_slice())
    }
}

/// Result of a batch signing attempt and per-updater fallback.
#[derive(Default)]
pub struct TssBatchResult {
    pub tickets: HashMap<String, PrefetchedTicket>,
    pub failed_updaters: Vec<String>,
}

/// Extract an updater's device-built signing request and response ticket from a
/// `getdevicesidepreflightinfo` result. The caller provides the nonce observed
/// before the restore; runtime use must compare it to the live nonce.
pub fn rider_from_device_preflight(
    preflight: &indexmap::IndexMap<String, XpcValue>,
    updater: &str,
    nonce: &[u8],
) -> Result<TssRider, RestoreError> {
    let request = preflight
        .get("DeviceInfoRequests")
        .and_then(XpcValue::as_dict)
        .and_then(|requests| requests.get(updater))
        .ok_or_else(|| RestoreError::Protocol(format!("preflight missing {updater} request")))?;
    let tags = preflight
        .get("DeviceInfoTags")
        .and_then(XpcValue::as_dict)
        .and_then(|tags| tags.get(updater))
        .and_then(XpcValue::as_dict)
        .ok_or_else(|| RestoreError::Protocol(format!("preflight missing {updater} tags")))?;
    let ticket_key = match tags.get("ResponseTags") {
        Some(XpcValue::Array(keys)) if keys.len() == 1 => keys[0]
            .as_str()
            .filter(|key| key.ends_with(",Ticket"))
            .ok_or_else(|| RestoreError::Protocol("preflight response ticket invalid".into()))?,
        _ => {
            return Err(RestoreError::Protocol(
                "preflight requires one response ticket".into(),
            ))
        }
    };
    let request = xpc_to_plist(request, 0)?.into_dictionary().ok_or_else(|| {
        RestoreError::Protocol("preflight TSS request is not a dictionary".into())
    })?;
    let rider = TssRider {
        updater: updater.into(),
        ticket_key: ticket_key.into(),
        nonce: nonce.to_vec(),
        request,
    };
    validate_rider(&rider)?;
    Ok(rider)
}

fn xpc_to_plist(value: &XpcValue, depth: usize) -> Result<plist::Value, RestoreError> {
    if depth > 64 {
        return Err(RestoreError::Protocol(
            "preflight TSS request nesting exceeds 64".into(),
        ));
    }
    Ok(match value {
        XpcValue::Bool(value) => plist::Value::Boolean(*value),
        XpcValue::Int64(value) => plist::Value::Integer((*value).into()),
        XpcValue::Uint64(value) => plist::Value::Integer((*value).into()),
        XpcValue::Double(value) => plist::Value::Real(*value),
        XpcValue::Data(value) => plist::Value::Data(value.to_vec()),
        XpcValue::String(value) => plist::Value::String(value.clone()),
        XpcValue::Array(values) => plist::Value::Array(
            values
                .iter()
                .map(|value| xpc_to_plist(value, depth + 1))
                .collect::<Result<_, _>>()?,
        ),
        XpcValue::Dictionary(values) => plist::Value::Dictionary(
            values
                .iter()
                .map(|(key, value)| Ok((key.clone(), xpc_to_plist(value, depth + 1)?)))
                .collect::<Result<_, RestoreError>>()?,
        ),
        _ => {
            return Err(RestoreError::Protocol(
                "unsupported preflight TSS field".into(),
            ))
        }
    })
}

/// Merge peripheral signing requests into one POST without mixing in AP ticket flags.
/// Distinct values for the same key are rejected; the caller can sign those riders
/// individually. A caller must supply chip-specific requests generated by the device
/// or verified against them; this function does not guess peripheral TSS fields.
pub fn build_tss_batch_request(riders: &[TssRider]) -> Result<plist::Dictionary, RestoreError> {
    if riders.is_empty() {
        return Err(RestoreError::Protocol("TSS batch has no riders".into()));
    }
    let mut merged = plist::Dictionary::new();
    merged.insert(
        "@UUID".into(),
        plist::Value::String(uuid::Uuid::new_v4().to_string().to_uppercase()),
    );
    for rider in riders {
        validate_rider(rider)?;
        for (key, value) in &rider.request {
            if key == "@UUID" {
                continue;
            }
            if key == "@ApImg4Ticket" && value == &plist::Value::Boolean(true) {
                return Err(RestoreError::Protocol(
                    "peripheral batch cannot request an AP ticket".into(),
                ));
            }
            if let Some(existing) = merged.get(key) {
                if existing != value {
                    return Err(RestoreError::Protocol(format!(
                        "TSS batch has conflicting {key} fields"
                    )));
                }
            } else {
                merged.insert(key.clone(), value.clone());
            }
        }
    }
    Ok(merged)
}

fn validate_rider(rider: &TssRider) -> Result<(), RestoreError> {
    if rider.updater.is_empty()
        || rider.ticket_key.is_empty()
        || rider.nonce.is_empty()
        || rider.nonce.len() > 64
        || rider.request.get(&format!("@{}", rider.ticket_key))
            != Some(&plist::Value::Boolean(true))
        || rider.request.get("@ApImg4Ticket") == Some(&plist::Value::Boolean(true))
    {
        return Err(RestoreError::Protocol(
            "invalid peripheral TSS rider".into(),
        ));
    }
    Ok(())
}

/// Sign all riders in one POST and retry individually if the combined request fails.
/// The signer callback permits an offline fake TSS service. Missing tickets remain
/// failures for the reactive signing path instead of being treated as success.
/// This legacy result discards attempt errors; use prefetch_tss_batch_preserving_errors
/// to observe those errors, including combined failures recovered by fallback.
pub async fn prefetch_tss_batch<F, Fut>(
    riders: &[TssRider],
    signer: F,
) -> Result<TssBatchResult, RestoreError>
where
    F: FnMut(plist::Dictionary) -> Fut,
    Fut: std::future::Future<Output = Result<plist::Dictionary, RestoreError>>,
{
    Ok(prefetch_tss_batch_impl(riders, signer, false)
        .await?
        .into_result())
}

/// Sign with the legacy fallback policy while retaining independent failures.
///
/// Invalid riders return Err before invoking the signer. Recovered combined
/// failures remain observable even if every final ticket succeeds. Missing
/// tickets have a typed observation without a guessed native error/class.
/// Errors are available to Rust callers; do not export their payloads as logs.
pub async fn prefetch_tss_batch_preserving_errors<F, Fut>(
    riders: &[TssRider],
    signer: F,
) -> Result<TssBatchOutcome, RestoreError>
where
    F: FnMut(plist::Dictionary) -> Fut,
    Fut: std::future::Future<Output = Result<plist::Dictionary, RestoreError>>,
{
    prefetch_tss_batch_impl(riders, signer, true).await
}

async fn prefetch_tss_batch_impl<F, Fut>(
    riders: &[TssRider],
    mut signer: F,
    preserve_errors: bool,
) -> Result<TssBatchOutcome, RestoreError>
where
    F: FnMut(plist::Dictionary) -> Fut,
    Fut: std::future::Future<Output = Result<plist::Dictionary, RestoreError>>,
{
    let mut result = TssBatchResult::default();
    let mut failures = Vec::new();
    if riders.is_empty() {
        return Ok(TssBatchOutcome::new(result, failures));
    }
    for rider in riders {
        validate_rider(rider)?;
    }
    match build_tss_batch_request(riders) {
        Ok(request) => match signer(request).await {
            Ok(response) => {
                for (index, rider) in riders.iter().enumerate() {
                    if !store_ticket(&mut result, rider, &response) {
                        record_batch_failure(
                            &mut failures,
                            preserve_errors,
                            TssBatchPhase::SignCombinedRequest,
                            Some(index),
                            None,
                        );
                        match signer(rider.request.clone()).await {
                            Ok(individual) if store_ticket(&mut result, rider, &individual) => {}
                            reply => {
                                record_batch_failure(
                                    &mut failures,
                                    preserve_errors,
                                    TssBatchPhase::SignIndividualRequest,
                                    Some(index),
                                    reply.err(),
                                );
                                result.failed_updaters.push(rider.updater.clone());
                            }
                        }
                    }
                }
                return Ok(TssBatchOutcome::new(result, failures));
            }
            Err(error) => record_batch_failure(
                &mut failures,
                preserve_errors,
                TssBatchPhase::SignCombinedRequest,
                None,
                Some(error),
            ),
        },
        Err(error) => record_batch_failure(
            &mut failures,
            preserve_errors,
            TssBatchPhase::BuildCombinedRequest,
            None,
            Some(error),
        ),
    }
    for (index, rider) in riders.iter().enumerate() {
        validate_rider(rider)?;
        match signer(rider.request.clone()).await {
            Ok(response) if store_ticket(&mut result, rider, &response) => {}
            reply => {
                record_batch_failure(
                    &mut failures,
                    preserve_errors,
                    TssBatchPhase::SignIndividualRequest,
                    Some(index),
                    reply.err(),
                );
                result.failed_updaters.push(rider.updater.clone());
            }
        }
    }
    Ok(TssBatchOutcome::new(result, failures))
}

fn record_batch_failure(
    failures: &mut Vec<TssBatchFailure>,
    preserve_errors: bool,
    phase: TssBatchPhase,
    rider_index: Option<usize>,
    error: Option<RestoreError>,
) {
    if preserve_errors {
        failures.push(TssBatchFailure::new(phase, rider_index, error));
    }
}

fn store_ticket(
    result: &mut TssBatchResult,
    rider: &TssRider,
    response: &plist::Dictionary,
) -> bool {
    if let Some(ticket) = response
        .get(&rider.ticket_key)
        .and_then(plist::Value::as_data)
        .filter(|ticket| !ticket.is_empty())
    {
        result.tickets.insert(
            rider.updater.clone(),
            PrefetchedTicket {
                updater: rider.updater.clone(),
                ticket_key: rider.ticket_key.clone(),
                nonce: rider.nonce.clone(),
                ticket: ticket.to_vec(),
            },
        );
        true
    } else {
        false
    }
}

/// POST one signing request to Apple's TSS with bounded time and response size.
pub async fn send_tss_request(
    request: &plist::Dictionary,
) -> Result<plist::Dictionary, RestoreError> {
    sign_tss_request(request).await
}

/// POST one signing request to a specified TSS endpoint with bounded time and response size.
pub async fn send_tss_request_with_client(
    client: &reqwest::Client,
    url: &str,
    request: &plist::Dictionary,
) -> Result<plist::Dictionary, RestoreError> {
    sign_tss_request_with_client(client, url, request).await
}

/// POST one signing request to Apple's TSS with bounded time and response size.
pub async fn sign_tss_request(
    request: &plist::Dictionary,
) -> Result<plist::Dictionary, RestoreError> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(120));
    let client = build_tss_client(client)?;
    sign_tss_request_with_client(&client, TSS_URL, request).await
}

fn build_tss_client(builder: reqwest::ClientBuilder) -> Result<reqwest::Client, RestoreError> {
    builder
        .build()
        .map_err(|error| native_http("build restore TSS client", error))
}

/// Sign against a specified endpoint, useful for local protocol simulation.
pub async fn sign_tss_request_with_client(
    client: &reqwest::Client,
    url: &str,
    request: &plist::Dictionary,
) -> Result<plist::Dictionary, RestoreError> {
    let mut body = LimitedWriter::new(MAX_TSS_REQUEST);
    let encoded = plist::to_writer_xml(&mut body, request);
    if body.overflowed {
        return Err(RestoreError::Protocol("TSS request exceeds 4 MiB".into()));
    }
    encoded.map_err(|error| {
        native_error(
            std::io::ErrorKind::InvalidInput,
            "encode restore TSS request",
            error,
        )
    })?;
    let mut response = client
        .post(url)
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header("User-Agent", "InetURL/1.0")
        .body(body.bytes)
        .send()
        .await
        .map_err(|error| native_http("send restore TSS request", error))?;
    if !response.status().is_success() {
        return Err(RestoreError::Protocol(format!(
            "TSS returned HTTP {}",
            response.status()
        )));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| native_http("read restore TSS response", error))?
    {
        if chunk.len() > MAX_TSS_RESPONSE - body.len() {
            return Err(RestoreError::Protocol("TSS response exceeds 16 MiB".into()));
        }
        body.extend_from_slice(&chunk);
    }
    parse_tss_response(&body)
}

struct LimitedWriter {
    bytes: Vec<u8>,
    limit: usize,
    overflowed: bool,
}

impl LimitedWriter {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            overflowed: false,
        }
    }
}

impl Write for LimitedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.limit - self.bytes.len() {
            self.overflowed = true;
            return Err(std::io::Error::other("TSS request size limit"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn parse_tss_response(body: &[u8]) -> Result<plist::Dictionary, RestoreError> {
    let body = std::str::from_utf8(body).map_err(|error| {
        native_error(
            std::io::ErrorKind::InvalidData,
            "decode restore TSS UTF-8",
            error,
        )
    })?;
    let status = body
        .split('&')
        .find_map(|field| field.strip_prefix("STATUS="));
    if status != Some("0") {
        return Err(RestoreError::Protocol("TSS did not return STATUS=0".into()));
    }
    let start = body
        .find("<?xml")
        .or_else(|| body.find("<plist"))
        .ok_or_else(|| RestoreError::Protocol("TSS response has no plist".into()))?;
    let value: plist::Value = plist::from_bytes(&body.as_bytes()[start..]).map_err(|error| {
        native_error(
            std::io::ErrorKind::InvalidData,
            "decode restore TSS plist",
            error,
        )
    })?;
    value
        .into_dictionary()
        .ok_or_else(|| RestoreError::Protocol("TSS response is not a dictionary".into()))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;
    use indexmap::IndexMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn rider(updater: &str, ticket_key: &str) -> TssRider {
        TssRider {
            updater: updater.into(),
            ticket_key: ticket_key.into(),
            nonce: vec![1, 2, 3],
            request: plist::Dictionary::from_iter([
                ("ApECID".into(), plist::Value::Integer(42.into())),
                (format!("@{ticket_key}"), plist::Value::Boolean(true)),
            ]),
        }
    }

    #[test]
    fn batch_keeps_peripheral_flags_and_rejects_ap_mix() {
        let mut rose = rider("Rose", "Rap,Ticket");
        rose.request
            .insert("@UUID".into(), plist::Value::String("rose-id".into()));
        let mut se = rider("SE", "SE2,Ticket");
        se.request
            .insert("@UUID".into(), plist::Value::String("se-id".into()));
        let request = build_tss_batch_request(&[rose, se]).unwrap();
        assert_eq!(request["@Rap,Ticket"], plist::Value::Boolean(true));
        assert_eq!(request["@SE2,Ticket"], plist::Value::Boolean(true));
        assert!(!request.contains_key("@ApImg4Ticket"));
        assert_ne!(request["@UUID"], plist::Value::String("rose-id".into()));
        let mut bad = rider("Rose", "Rap,Ticket");
        bad.request
            .insert("@ApImg4Ticket".into(), plist::Value::Boolean(true));
        assert!(build_tss_batch_request(&[bad]).is_err());
    }

    #[test]
    fn extracts_device_generated_rider_without_guessing_chip_fields() {
        let preflight = IndexMap::from([
            (
                "DeviceInfoRequests".into(),
                XpcValue::Dictionary(IndexMap::from([(
                    "Rose".into(),
                    XpcValue::Dictionary(IndexMap::from([
                        ("@Rap,Ticket".into(), XpcValue::Bool(true)),
                        ("Rap,ChipID".into(), XpcValue::Int64(8228)),
                    ])),
                )])),
            ),
            (
                "DeviceInfoTags".into(),
                XpcValue::Dictionary(IndexMap::from([(
                    "Rose".into(),
                    XpcValue::Dictionary(IndexMap::from([(
                        "ResponseTags".into(),
                        XpcValue::Array(vec![XpcValue::String("Rap,Ticket".into())]),
                    )])),
                )])),
            ),
        ]);
        let rider = rider_from_device_preflight(&preflight, "Rose", &[1, 2]).unwrap();
        assert_eq!(
            rider.request["Rap,ChipID"],
            plist::Value::Integer(8228.into())
        );
        assert_eq!(rider.ticket_key, "Rap,Ticket");
    }

    #[tokio::test]
    async fn batch_failure_retries_individually_and_checks_nonce() {
        let calls = Arc::new(AtomicUsize::new(0));
        let result = prefetch_tss_batch(
            &[rider("Rose", "Rap,Ticket"), rider("SE", "SE2,Ticket")],
            |request| {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    if request.contains_key("@Rap,Ticket") && request.contains_key("@SE2,Ticket") {
                        return Err(RestoreError::Protocol(
                            "fixture rejects combined request".into(),
                        ));
                    }
                    if request.contains_key("@Rap,Ticket") {
                        Ok(plist::Dictionary::from_iter([(
                            "Rap,Ticket",
                            plist::Value::Data(vec![9]),
                        )]))
                    } else {
                        Err(RestoreError::Protocol("fixture rejects SE".into()))
                    }
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(result.failed_updaters, ["SE"]);
        assert_eq!(result.tickets["Rose"].for_nonce(&[1, 2, 3]), Some(&[9][..]));
        assert_eq!(result.tickets["Rose"].for_nonce(&[4, 5, 6]), None);
    }

    #[tokio::test]
    async fn missing_ticket_in_combined_reply_retries_that_rider() {
        let calls = Arc::new(AtomicUsize::new(0));
        let result = prefetch_tss_batch(
            &[rider("Rose", "Rap,Ticket"), rider("SE", "SE2,Ticket")],
            |request| {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let mut reply = plist::Dictionary::new();
                    if request.contains_key("@Rap,Ticket") {
                        reply.insert("Rap,Ticket".into(), plist::Value::Data(vec![1]));
                    }
                    if request.contains_key("@SE2,Ticket") && !request.contains_key("@Rap,Ticket") {
                        reply.insert("SE2,Ticket".into(), plist::Value::Data(vec![2]));
                    }
                    Ok(reply)
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(result.tickets.len(), 2);
        assert!(result.failed_updaters.is_empty());
    }

    #[test]
    fn parses_tss_fixture_without_echoing_rejected_response() {
        let mut body = b"STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING=".to_vec();
        plist::to_writer_xml(
            &mut body,
            &plist::Dictionary::from_iter([("Rap,Ticket", plist::Value::Data(vec![1, 2]))]),
        )
        .unwrap();
        assert_eq!(
            parse_tss_response(&body).unwrap()["Rap,Ticket"].as_data(),
            Some(&[1, 2][..])
        );
        assert!(parse_tss_response(b"STATUS=94&MESSAGE=private-detail").is_err());
    }

    #[tokio::test]
    async fn fake_tss_rejects_http_error_and_oversized_body() {
        for (status, body, expected) in [
            ("503 Unavailable", vec![b'x'; 8], "HTTP 503"),
            ("200 OK", vec![b'x'; MAX_TSS_RESPONSE + 1], "exceeds 16 MiB"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0u8; 4096];
                let _ = stream.read(&mut request).await.unwrap();
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).await.unwrap();
                if status == "200 OK" {
                    stream.write_all(&body).await.unwrap();
                }
            });
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap();
            let error = sign_tss_request_with_client(
                &client,
                &format!("http://{address}/TSS/controller?action=2"),
                &rider("Rose", "Rap,Ticket").request,
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains(expected));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn fake_tss_accepts_xml_plist_post_and_returns_ticket() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 4096];
            let count = stream.read(&mut request).await.unwrap();
            let text = std::str::from_utf8(&request[..count]).unwrap();
            assert!(text.starts_with("POST /TSS/controller?action=2 HTTP/1.1"));
            let mut body = b"STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING=".to_vec();
            plist::to_writer_xml(
                &mut body,
                &plist::Dictionary::from_iter([("Rap,Ticket", plist::Value::Data(vec![9]))]),
            )
            .unwrap();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let response = sign_tss_request_with_client(
            &client,
            &format!("http://{address}/TSS/controller?action=2"),
            &rider("Rose", "Rap,Ticket").request,
        )
        .await
        .unwrap();
        assert_eq!(response["Rap,Ticket"].as_data(), Some(&[9][..]));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn tss_request_budget_rejects_before_network() {
        let mut request = rider("Rose", "Rap,Ticket").request;
        request.insert(
            "Oversized".into(),
            plist::Value::Data(vec![0; MAX_TSS_REQUEST]),
        );
        let client = reqwest::Client::new();
        let error = sign_tss_request_with_client(&client, "http://127.0.0.1:1", &request)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("exceeds 4 MiB"));
    }

    fn rule(
        conditions: Vec<(&str, plist::Value)>,
        actions: Vec<(&str, plist::Value)>,
    ) -> plist::Value {
        plist::Value::Dictionary(plist::Dictionary::from_iter([
            (
                "Conditions".to_string(),
                plist::Value::Dictionary(
                    conditions
                        .into_iter()
                        .map(|(k, v)| (k.to_string(), v))
                        .collect(),
                ),
            ),
            (
                "Actions".to_string(),
                plist::Value::Dictionary(
                    actions
                        .into_iter()
                        .map(|(k, v)| (k.to_string(), v))
                        .collect(),
                ),
            ),
        ]))
    }

    #[test]
    fn build_ap_tss_request_honors_rules_filtering_and_manifest_properties() {
        let manifest = plist::Dictionary::from_iter([
            (
                "iBoot".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([
                    ("Trusted".to_string(), plist::Value::Boolean(true)),
                    (
                        "Info".to_string(),
                        plist::Value::Dictionary(plist::Dictionary::from_iter([
                            ("IsFirmwarePayload".to_string(), plist::Value::Boolean(true)),
                            (
                                "RestoreRequestRules".to_string(),
                                plist::Value::Array(vec![
                                    rule(
                                        vec![
                                            ("ApRawProductionMode", plist::Value::Boolean(true)),
                                            ("ApRawSecurityMode", plist::Value::Boolean(true)),
                                        ],
                                        vec![
                                            ("EPRO", plist::Value::Boolean(true)),
                                            ("ESEC", plist::Value::Boolean(true)),
                                            ("Skip255", plist::Value::Integer(255u64.into())),
                                        ],
                                    ),
                                    rule(
                                        vec![("ApRawProductionMode", plist::Value::Boolean(false))],
                                        vec![("EPRO", plist::Value::Boolean(false))],
                                    ),
                                ]),
                            ),
                        ])),
                    ),
                ])),
            ),
            (
                "BasebandFirmware".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "Info".to_string(),
                    plist::Value::Dictionary(plist::Dictionary::from_iter([(
                        "RestoreRequestRules".to_string(),
                        plist::Value::Array(vec![]),
                    )])),
                )])),
            ),
            (
                "Cryptex1,AppOS".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "Info".to_string(),
                    plist::Value::Dictionary(plist::Dictionary::from_iter([(
                        "RestoreRequestRules".to_string(),
                        plist::Value::Array(vec![]),
                    )])),
                )])),
            ),
            (
                "NoRulesImg4".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "Info".to_string(),
                    plist::Value::Dictionary(plist::Dictionary::new()),
                )])),
            ),
            (
                "FtabBlob".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "Info".to_string(),
                    plist::Value::Dictionary(plist::Dictionary::from_iter([
                        ("IsFTAB".to_string(), plist::Value::Boolean(true)),
                        (
                            "RestoreRequestRules".to_string(),
                            plist::Value::Array(vec![]),
                        ),
                    ])),
                )])),
            ),
        ]);

        let identity = plist::Dictionary::from_iter([
            ("ApBoardID".to_string(), plist::Value::String("0x0c".into())),
            (
                "ApChipID".to_string(),
                plist::Value::String("0x8110".into()),
            ),
            (
                "ApSecurityDomain".to_string(),
                plist::Value::Integer(1u64.into()),
            ),
            (
                "Ap,OSEnvironment".to_string(),
                plist::Value::Integer(6u64.into()),
            ),
            (
                "Ap,CurrentOSSecurityVersion".to_string(),
                plist::Value::String("17.5.1".into()),
            ),
            ("Ap,CustomFlag".to_string(), plist::Value::Boolean(true)),
            ("NeRDEpoch".to_string(), plist::Value::Integer(2u64.into())),
            (
                "Info".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([
                    (
                        "RequestManifestProperties".to_string(),
                        plist::Value::Array(vec![
                            plist::Value::String("Ap,CustomFlag".into()),
                            plist::Value::String("Ap,InfoOnlyProp".into()),
                            plist::Value::String("Ap,MissingProp".into()),
                        ]),
                    ),
                    (
                        "Ap,InfoOnlyProp".to_string(),
                        plist::Value::String("from-info".into()),
                    ),
                ])),
            ),
            ("Manifest".to_string(), plist::Value::Dictionary(manifest)),
        ]);

        let params = ApTssParams {
            ecid: 0x1234_5678,
            ap_nonce: Some(vec![0xaa, 0xbb]),
            sep_nonce: Some(vec![0xcc, 0xdd]),
            production_mode: true,
            security_mode: true,
            supports_img4: true,
            uid_mode: Some(false),
            request_bb_ticket: false,
            ..ApTssParams::default()
        };
        let debug = format!("{params:?}");
        assert!(!debug.contains("305419896"));
        assert!(!debug.contains("12345678"));
        assert!(!debug.contains("aabb"));

        let req = build_ap_tss_request(&identity, &params).unwrap();
        assert_eq!(req["@ApImg4Ticket"], plist::Value::Boolean(true));
        assert!(!req.contains_key("@BBTicket"));
        assert_eq!(req["@HostPlatformInfo"], plist::Value::String("mac".into()));
        assert_eq!(
            req["@VersionInfo"],
            plist::Value::String(TSS_CLIENT_VERSION_STRING.into())
        );
        assert!(req.contains_key("@UUID"));
        assert_eq!(req["ApBoardID"], plist::Value::Integer(0x0cu64.into()));
        assert_eq!(req["ApChipID"], plist::Value::Integer(0x8110u64.into()));
        assert_eq!(req["ApECID"], plist::Value::Integer(0x1234_5678u64.into()));
        assert_eq!(req["ApSecurityDomain"], plist::Value::Integer(1u64.into()));
        assert_eq!(req["ApNonce"], plist::Value::Data(vec![0xaa, 0xbb]));
        assert_eq!(req["SepNonce"], plist::Value::Data(vec![0xcc, 0xdd]));
        assert_eq!(req["ApProductionMode"], plist::Value::Boolean(true));
        assert_eq!(req["ApSecurityMode"], plist::Value::Boolean(true));
        assert_eq!(req["UID_MODE"], plist::Value::Boolean(false));
        assert_eq!(req["Ap,OSEnvironment"], plist::Value::Integer(6u64.into()));
        assert_eq!(
            req["Ap,CurrentOSSecurityVersion"],
            plist::Value::String("17.5.1".into())
        );
        assert_eq!(req["Ap,CustomFlag"], plist::Value::Boolean(true));
        assert_eq!(
            req["Ap,InfoOnlyProp"],
            plist::Value::String("from-info".into())
        );
        assert!(!req.contains_key("Ap,MissingProp"));
        assert_eq!(req["PermitNeRDPivot"], plist::Value::Data(Vec::new()));

        assert!(!req.contains_key("BasebandFirmware"));
        assert!(!req.contains_key("Cryptex1,AppOS"));
        assert!(!req.contains_key("NoRulesImg4"));
        assert!(!req.contains_key("FtabBlob"));

        let iboot = req["iBoot"].as_dictionary().unwrap();
        assert!(!iboot.contains_key("Info"));
        assert_eq!(iboot["EPRO"], plist::Value::Boolean(true));
        assert_eq!(iboot["ESEC"], plist::Value::Boolean(true));
        assert!(!iboot.contains_key("Skip255"));
        assert_eq!(iboot["Digest"], plist::Value::Data(Vec::new()));

        // Dev rule + optional @BBTicket + RequiresUIDMode override.
        let mut dev_identity = identity.clone();
        dev_identity
            .get_mut("Info")
            .and_then(plist::Value::as_dictionary_mut)
            .unwrap()
            .insert("RequiresUIDMode".into(), plist::Value::Boolean(true));
        let dev_params = ApTssParams {
            ecid: 42,
            production_mode: false,
            security_mode: false,
            uid_mode: Some(true),
            request_bb_ticket: true,
            ..ApTssParams::default()
        };
        let dev_req = build_ap_tss_request(&dev_identity, &dev_params).unwrap();
        assert_eq!(dev_req["@BBTicket"], plist::Value::Boolean(true));
        assert_eq!(dev_req["UID_MODE"], plist::Value::Boolean(false));
        assert_eq!(dev_req["Ap,SikaFuse"], plist::Value::Integer(0u64.into()));
        assert_eq!(
            dev_req["iBoot"].as_dictionary().unwrap()["EPRO"],
            plist::Value::Boolean(false)
        );
    }

    #[tokio::test]
    async fn send_tss_request_with_client_roundtrips_ap_ticket() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 4096];
            let count = stream.read(&mut request).await.unwrap();
            let text = std::str::from_utf8(&request[..count]).unwrap();
            assert!(text.starts_with("POST /TSS/controller?action=2 HTTP/1.1"));
            let mut body = b"STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING=".to_vec();
            plist::to_writer_xml(
                &mut body,
                &plist::Dictionary::from_iter([(
                    "ApImg4Ticket",
                    plist::Value::Data(vec![0xde, 0xad, 0xbe, 0xef]),
                )]),
            )
            .unwrap();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let response = send_tss_request_with_client(
            &client,
            &format!("http://{address}/TSS/controller?action=2"),
            &plist::Dictionary::from_iter([("@ApImg4Ticket", plist::Value::Boolean(true))]),
        )
        .await
        .unwrap();
        assert_eq!(
            response["ApImg4Ticket"].as_data(),
            Some(&[0xde, 0xad, 0xbe, 0xef][..])
        );
        server.await.unwrap();
    }
}
