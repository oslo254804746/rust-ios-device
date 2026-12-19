//! Classic USB lockdown `Pair` and wireless PIN `PairCU` pairing flows.
//!
//! References:
//! - `pymobiledevice3/lockdown.py` (`pair`, `pair_cu`, `_cu_pairing_create`, `_cu_request`)
//! - `go-ios/ios/pair.go`

#[cfg(any(feature = "tunnel", test))]
use chacha20poly1305::{
    aead::{Aead, KeyInit},
    ChaCha20Poly1305,
};
use hkdf::Hkdf;
use sha2::Sha512;
#[cfg(any(feature = "tunnel", feature = "supervised-pair", test))]
use tokio::io::{AsyncRead, AsyncWrite};
use zeroize::Zeroizing;

#[cfg(any(feature = "tunnel", feature = "supervised-pair"))]
use crate::lockdown::protocol::GetValueRequest;
#[cfg(any(feature = "tunnel", feature = "supervised-pair", test))]
use crate::lockdown::protocol::{recv_lockdown, send_lockdown};
use crate::lockdown::LockdownError;
#[cfg(feature = "tunnel")]
use crate::proto::tlv::TlvBuffer;

#[cfg(feature = "tunnel")]
const TLV_METHOD: u8 = 0x00;
#[cfg(feature = "tunnel")]
const TLV_IDENTIFIER: u8 = 0x01;
#[cfg(feature = "tunnel")]
const TLV_SALT: u8 = 0x02;
#[cfg(feature = "tunnel")]
const TLV_PUBLIC_KEY: u8 = 0x03;
#[cfg(feature = "tunnel")]
const TLV_PROOF: u8 = 0x04;
#[cfg(feature = "tunnel")]
const TLV_ENCRYPTED_DATA: u8 = 0x05;
#[cfg(feature = "tunnel")]
const TLV_STATE: u8 = 0x06;
#[cfg(feature = "tunnel")]
const TLV_ERROR: u8 = 0x07;
#[cfg(feature = "tunnel")]
const TLV_SIGNATURE: u8 = 0x0A;
#[cfg(feature = "tunnel")]
const TLV_INFO: u8 = 0x11;
#[cfg(feature = "tunnel")]
const TLV_ACL: u8 = 0x12;

#[cfg(any(feature = "tunnel", feature = "supervised-pair"))]
const PAIR_DIALOG_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
#[cfg(any(feature = "tunnel", feature = "supervised-pair"))]
const PAIR_DIALOG_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Generated pair record plus metadata returned by classic `Pair` or wireless `PairCU`.
#[derive(Clone)]
pub struct PairedLockdownRecord {
    pub udid: Option<String>,
    pub device_certificate: Vec<u8>,
    pub host_certificate: Vec<u8>,
    pub host_private_key: Zeroizing<Vec<u8>>,
    pub root_certificate: Vec<u8>,
    pub root_private_key: Zeroizing<Vec<u8>>,
    pub host_id: String,
    pub system_buid: String,
    pub escrow_bag: Option<Vec<u8>>,
    pub wifi_mac_address: Option<String>,
}

impl std::fmt::Debug for PairedLockdownRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairedLockdownRecord")
            .field(
                "udid",
                &self.udid.as_deref().map(crate::redaction::diagnostic_id),
            )
            .field("has_escrow_bag", &self.escrow_bag.is_some())
            .field("has_wifi_mac", &self.wifi_mac_address.is_some())
            .finish_non_exhaustive()
    }
}

/// Persist a [`PairedLockdownRecord`] in standard owner-only lockdown plist format.
pub fn save_lockdown_pair_record(
    record: &PairedLockdownRecord,
    path: &std::path::Path,
) -> Result<(), LockdownError> {
    use plist::Value;

    let mut dict = plist::Dictionary::new();
    dict.insert(
        "DeviceCertificate".into(),
        Value::Data(record.device_certificate.clone()),
    );
    dict.insert(
        "HostCertificate".into(),
        Value::Data(record.host_certificate.clone()),
    );
    dict.insert(
        "HostPrivateKey".into(),
        Value::Data(record.host_private_key.to_vec()),
    );
    dict.insert(
        "RootCertificate".into(),
        Value::Data(record.root_certificate.clone()),
    );
    dict.insert(
        "RootPrivateKey".into(),
        Value::Data(record.root_private_key.to_vec()),
    );
    dict.insert("HostID".into(), Value::String(record.host_id.clone()));
    dict.insert(
        "SystemBUID".into(),
        Value::String(record.system_buid.clone()),
    );
    if let Some(escrow) = &record.escrow_bag {
        dict.insert("EscrowBag".into(), Value::Data(escrow.clone()));
    }
    if let Some(mac) = &record.wifi_mac_address {
        dict.insert("WiFiMACAddress".into(), Value::String(mac.clone()));
    }

    let mut buf = Vec::new();
    plist::to_writer_xml(&mut buf, &Value::Dictionary(dict)).map_err(|error| {
        super::error_context::native(
            std::io::ErrorKind::Other,
            "serialize lockdown pairing record plist",
            error,
        )
    })?;
    crate::secret_file::write_secret(path, &buf).map_err(|error| {
        super::error_context::native(error.kind(), "write lockdown pairing record", error)
    })?;
    Ok(())
}

/// Build a classic lockdown `Pair` request dictionary (no private keys included).
pub fn build_classic_pair_request(
    device_certificate: &[u8],
    host_certificate: &[u8],
    root_certificate: &[u8],
    host_id: &str,
    system_buid: &str,
    wifi_mac_address: Option<&str>,
    host_name: &str,
) -> plist::Value {
    use plist::Value;

    let mut pair_record = plist::Dictionary::new();
    pair_record.insert(
        "DeviceCertificate".into(),
        Value::Data(device_certificate.to_vec()),
    );
    pair_record.insert(
        "HostCertificate".into(),
        Value::Data(host_certificate.to_vec()),
    );
    pair_record.insert(
        "RootCertificate".into(),
        Value::Data(root_certificate.to_vec()),
    );
    pair_record.insert("HostID".into(), Value::String(host_id.to_string()));
    pair_record.insert("SystemBUID".into(), Value::String(system_buid.to_string()));
    if let Some(mac) = wifi_mac_address {
        pair_record.insert("WiFiMACAddress".into(), Value::String(mac.to_string()));
    }

    let mut options = plist::Dictionary::new();
    options.insert("ExtendedPairingErrors".into(), Value::Boolean(true));

    let mut req = plist::Dictionary::new();
    req.insert("Label".into(), Value::String("ios-rs".into()));
    req.insert("Request".into(), Value::String("Pair".into()));
    req.insert("ProtocolVersion".into(), Value::String("2".into()));
    req.insert("HostName".into(), Value::String(host_name.to_string()));
    req.insert("PairRecord".into(), Value::Dictionary(pair_record));
    req.insert("PairingOptions".into(), Value::Dictionary(options));
    Value::Dictionary(req)
}

/// Build a `CUPairingCreate` request dictionary carrying a TLV8 payload.
pub fn build_cu_pairing_create_request(flags: u8, payload: &[u8]) -> plist::Value {
    use plist::Value;

    let mut req = plist::Dictionary::new();
    req.insert("Label".into(), Value::String("ios-rs".into()));
    req.insert("Request".into(), Value::String("CUPairingCreate".into()));
    req.insert("Flags".into(), Value::Integer(u64::from(flags).into()));
    req.insert("Payload".into(), Value::Data(payload.to_vec()));
    req.insert("ProtocolVersion".into(), Value::Integer(2u64.into()));
    Value::Dictionary(req)
}

/// Build the inner plaintext dictionary sent inside an encrypted `PairCU` request.
pub fn build_pair_cu_payload(
    device_certificate: &[u8],
    host_certificate: &[u8],
    root_certificate: &[u8],
    host_id: &str,
    system_buid: &str,
) -> plist::Value {
    use plist::Value;

    let mut pair_record = plist::Dictionary::new();
    pair_record.insert(
        "DeviceCertificate".into(),
        Value::Data(device_certificate.to_vec()),
    );
    pair_record.insert(
        "HostCertificate".into(),
        Value::Data(host_certificate.to_vec()),
    );
    pair_record.insert(
        "RootCertificate".into(),
        Value::Data(root_certificate.to_vec()),
    );
    pair_record.insert("HostID".into(), Value::String(host_id.to_string()));
    pair_record.insert("SystemBUID".into(), Value::String(system_buid.to_string()));

    let mut options = plist::Dictionary::new();
    options.insert("ExtendedPairingErrors".into(), Value::Boolean(true));

    let mut payload = plist::Dictionary::new();
    payload.insert("PairRecord".into(), Value::Dictionary(pair_record));
    payload.insert("PairingOptions".into(), Value::Dictionary(options));
    Value::Dictionary(payload)
}

/// Build an encrypted CU envelope request (`GetValueCU`, `PairCU`, etc.).
pub fn build_cu_encrypted_request(
    request_name: &str,
    encrypted_payload: &[u8],
    nonce: &[u8; 12],
) -> plist::Value {
    use plist::Value;

    let mut req = plist::Dictionary::new();
    req.insert("Label".into(), Value::String("ios-rs".into()));
    req.insert("Request".into(), Value::String(request_name.to_string()));
    req.insert("Payload".into(), Value::Data(encrypted_payload.to_vec()));
    req.insert("Nonce".into(), Value::Data(nonce.to_vec()));
    req.insert("ProtocolVersion".into(), Value::Integer(2u64.into()));
    Value::Dictionary(req)
}

/// Derive a directional ChaCha20-Poly1305 key (`b"Write"` or `b"Read"`) for CU requests.
pub fn derive_cu_direction_key(cu_key: &[u8], direction: &[u8]) -> Result<[u8; 32], LockdownError> {
    let mut salt = Vec::with_capacity(direction.len() + b"KeySaltMDLD".len());
    salt.extend_from_slice(direction);
    salt.extend_from_slice(b"KeySaltMDLD");

    let mut info = Vec::with_capacity(direction.len() + b"KeyInfoMDLD".len());
    info.extend_from_slice(direction);
    info.extend_from_slice(b"KeyInfoMDLD");

    hkdf_sha512(cu_key, &salt, &info)
}

fn hkdf_sha512(ikm: &[u8], salt: &[u8], info: &[u8]) -> Result<[u8; 32], LockdownError> {
    let hk = Hkdf::<Sha512>::new(if salt.is_empty() { None } else { Some(salt) }, ikm);
    let mut out = [0u8; 32];
    hk.expand(info, &mut out).map_err(|error| {
        super::error_context::native(std::io::ErrorKind::InvalidInput, "expand CU HKDF", error)
    })?;
    Ok(out)
}

#[cfg(feature = "tunnel")]
fn cu_msg_nonce(label: &[u8; 8]) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(label);
    nonce
}

#[cfg(feature = "tunnel")]
fn describe_pairing_tlv_error(code: Option<u8>) -> &'static str {
    match code {
        Some(0x01) => "unknown pairing error",
        Some(0x02) => "authentication failed (invalid PIN or pairing proof rejected)",
        Some(0x03) => "device requested backoff; wait before retrying",
        Some(0x04) => "maximum number of paired hosts reached",
        Some(0x05) => "maximum pairing attempts exceeded",
        Some(0x06) => "pairing unavailable",
        Some(0x07) => "device is busy",
        _ => "device rejected pairing",
    }
}

#[cfg(any(feature = "tunnel", feature = "supervised-pair"))]
mod cert_gen {
    use openssl::asn1::Asn1Time;
    use openssl::bn::BigNum;
    use openssl::hash::MessageDigest;
    use openssl::pkey::{HasPublic, PKey, Private};
    use openssl::rsa::Rsa;
    use openssl::x509::extension::{BasicConstraints, KeyUsage, SubjectKeyIdentifier};
    use openssl::x509::{X509Builder, X509NameBuilder, X509};
    use zeroize::Zeroizing;

    use crate::lockdown::LockdownError;

    pub(super) struct CertChain {
        pub(super) device_certificate: Vec<u8>,
        pub(super) host_certificate: Vec<u8>,
        pub(super) host_private_key: Zeroizing<Vec<u8>>,
        pub(super) root_certificate: Vec<u8>,
        pub(super) root_private_key: Zeroizing<Vec<u8>>,
        pub(super) host_id: String,
    }

    fn backend_error(phase: &'static str, error: openssl::error::ErrorStack) -> LockdownError {
        crate::lockdown::error_context::native(std::io::ErrorKind::Other, phase, error)
    }

    pub(super) fn generate_pairing_certs(
        device_public_key_pem: &[u8],
    ) -> Result<CertChain, LockdownError> {
        let device_pkey = PKey::public_key_from_pem(device_public_key_pem).map_err(|error| {
            crate::lockdown::error_context::native(
                std::io::ErrorKind::InvalidData,
                "parse device public key PEM",
                error,
            )
        })?;

        let root_rsa = Rsa::generate(2048)
            .map_err(|error| backend_error("RSA key generation failed", error))?;
        let root_pkey = PKey::from_rsa(root_rsa)
            .map_err(|error| backend_error("PKey from RSA failed", error))?;

        let host_rsa = Rsa::generate(2048)
            .map_err(|error| backend_error("RSA key generation failed", error))?;
        let host_pkey = PKey::from_rsa(host_rsa)
            .map_err(|error| backend_error("PKey from RSA failed", error))?;

        let root_cert = build_root_cert(&root_pkey)?;
        let host_cert = build_signed_cert(&host_pkey, &root_cert, &root_pkey)?;
        let device_cert = build_signed_cert(&device_pkey, &root_cert, &root_pkey)?;

        let host_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        Ok(CertChain {
            device_certificate: device_cert
                .to_pem()
                .map_err(|error| backend_error("device cert to PEM failed", error))?,
            host_certificate: host_cert
                .to_pem()
                .map_err(|error| backend_error("host cert to PEM failed", error))?,
            host_private_key: Zeroizing::new(
                host_pkey
                    .private_key_to_pem_pkcs8()
                    .map_err(|error| backend_error("host key to PEM failed", error))?,
            ),
            root_certificate: root_cert
                .to_pem()
                .map_err(|error| backend_error("root cert to PEM failed", error))?,
            root_private_key: Zeroizing::new(
                root_pkey
                    .private_key_to_pem_pkcs8()
                    .map_err(|error| backend_error("root key to PEM failed", error))?,
            ),
            host_id,
        })
    }

    fn build_root_cert(pkey: &PKey<Private>) -> Result<X509, LockdownError> {
        let mut builder =
            X509Builder::new().map_err(|error| backend_error("X509Builder::new failed", error))?;
        builder
            .set_version(2)
            .map_err(|error| backend_error("set_version failed", error))?;
        let serial = BigNum::from_u32(0)
            .and_then(|bn| bn.to_asn1_integer())
            .map_err(|error| backend_error("serial number failed", error))?;
        builder
            .set_serial_number(&serial)
            .map_err(|error| backend_error("set_serial_number failed", error))?;
        let name = X509NameBuilder::new()
            .map(|b| b.build())
            .map_err(|error| backend_error("X509Name build failed", error))?;
        builder
            .set_subject_name(&name)
            .map_err(|error| backend_error("set_subject_name failed", error))?;
        builder
            .set_issuer_name(&name)
            .map_err(|error| backend_error("set_issuer_name failed", error))?;
        let not_before =
            Asn1Time::days_from_now(0).map_err(|error| backend_error("Asn1Time failed", error))?;
        let not_after = Asn1Time::days_from_now(3650)
            .map_err(|error| backend_error("Asn1Time failed", error))?;
        builder
            .set_not_before(&not_before)
            .map_err(|error| backend_error("set_not_before failed", error))?;
        builder
            .set_not_after(&not_after)
            .map_err(|error| backend_error("set_not_after failed", error))?;
        builder
            .set_pubkey(pkey)
            .map_err(|error| backend_error("set_pubkey failed", error))?;
        let basic = BasicConstraints::new()
            .critical()
            .ca()
            .build()
            .map_err(|error| backend_error("BasicConstraints build failed", error))?;
        builder
            .append_extension(basic)
            .map_err(|error| backend_error("append BasicConstraints failed", error))?;
        let ski = SubjectKeyIdentifier::new()
            .build(&builder.x509v3_context(None, None))
            .map_err(|error| backend_error("SKI build failed", error))?;
        builder
            .append_extension(ski)
            .map_err(|error| backend_error("append SKI failed", error))?;
        builder
            .sign(pkey, MessageDigest::sha1())
            .map_err(|error| backend_error("sign root cert failed", error))?;
        Ok(builder.build())
    }

    fn build_signed_cert(
        subject_pkey: &PKey<impl HasPublic>,
        issuer_cert: &X509,
        issuer_pkey: &PKey<Private>,
    ) -> Result<X509, LockdownError> {
        let mut builder =
            X509Builder::new().map_err(|error| backend_error("X509Builder::new failed", error))?;
        builder
            .set_version(2)
            .map_err(|error| backend_error("set_version failed", error))?;
        let serial = BigNum::from_u32(0)
            .and_then(|bn| bn.to_asn1_integer())
            .map_err(|error| backend_error("serial number failed", error))?;
        builder
            .set_serial_number(&serial)
            .map_err(|error| backend_error("set_serial_number failed", error))?;
        let name = X509NameBuilder::new()
            .map(|b| b.build())
            .map_err(|error| backend_error("X509Name build failed", error))?;
        builder
            .set_subject_name(&name)
            .map_err(|error| backend_error("set_subject_name failed", error))?;
        builder
            .set_issuer_name(issuer_cert.subject_name())
            .map_err(|error| backend_error("set_issuer_name failed", error))?;
        let not_before =
            Asn1Time::days_from_now(0).map_err(|error| backend_error("Asn1Time failed", error))?;
        let not_after = Asn1Time::days_from_now(3650)
            .map_err(|error| backend_error("Asn1Time failed", error))?;
        builder
            .set_not_before(&not_before)
            .map_err(|error| backend_error("set_not_before failed", error))?;
        builder
            .set_not_after(&not_after)
            .map_err(|error| backend_error("set_not_after failed", error))?;
        builder
            .set_pubkey(subject_pkey)
            .map_err(|error| backend_error("set_pubkey failed", error))?;
        let basic = BasicConstraints::new()
            .critical()
            .build()
            .map_err(|error| backend_error("BasicConstraints build failed", error))?;
        builder
            .append_extension(basic)
            .map_err(|error| backend_error("append BasicConstraints failed", error))?;
        let key_usage = KeyUsage::new()
            .digital_signature()
            .key_encipherment()
            .build()
            .map_err(|error| backend_error("KeyUsage build failed", error))?;
        builder
            .append_extension(key_usage)
            .map_err(|error| backend_error("append KeyUsage failed", error))?;
        let ski = SubjectKeyIdentifier::new()
            .build(&builder.x509v3_context(Some(issuer_cert), None))
            .map_err(|error| backend_error("SKI build failed", error))?;
        builder
            .append_extension(ski)
            .map_err(|error| backend_error("append SKI failed", error))?;
        builder
            .sign(issuer_pkey, MessageDigest::sha1())
            .map_err(|error| backend_error("sign cert failed", error))?;
        Ok(builder.build())
    }
}

#[cfg(any(feature = "tunnel", feature = "supervised-pair"))]
async fn query_unpaired_value<S>(
    stream: &mut S,
    key: &str,
) -> Result<Option<plist::Value>, LockdownError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    send_lockdown(
        stream,
        &GetValueRequest {
            label: "ios-rs",
            request: "GetValue",
            domain: None,
            key: Some(key),
        },
    )
    .await?;
    let resp: plist::Value = recv_lockdown(stream).await?;
    let dict = resp.as_dictionary().ok_or_else(|| {
        LockdownError::Protocol("GetValue returned a non-dictionary response".into())
    })?;
    if let Some(error) = dict.get("Error").and_then(plist::Value::as_string) {
        return Err(LockdownError::Protocol(format!(
            "GetValue {key} failed: {error}"
        )));
    }
    Ok(dict.get("Value").cloned())
}

/// Perform classic USB lockdown `Pair` on a raw (non-TLS) usbmux lockdown stream.
///
/// The caller must ensure `stream` is connected over USB, not network lockdown.
#[cfg(any(feature = "tunnel", feature = "supervised-pair"))]
pub async fn pair_classic<S>(
    stream: &mut S,
    system_buid: &str,
    host_name: &str,
) -> Result<PairedLockdownRecord, LockdownError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let device_pub_pem = match query_unpaired_value(stream, "DevicePublicKey").await? {
        Some(plist::Value::Data(data)) => data,
        other => {
            return Err(LockdownError::Protocol(format!(
                "DevicePublicKey: expected Data, got {other:?}"
            )));
        }
    };
    let wifi_mac = query_unpaired_value(stream, "WiFiAddress")
        .await
        .ok()
        .flatten()
        .and_then(|value| value.as_string().map(ToOwned::to_owned));

    let certs = cert_gen::generate_pairing_certs(&device_pub_pem)?;
    let request = build_classic_pair_request(
        &certs.device_certificate,
        &certs.host_certificate,
        &certs.root_certificate,
        &certs.host_id,
        system_buid,
        wifi_mac.as_deref(),
        host_name,
    );

    let deadline = tokio::time::Instant::now() + PAIR_DIALOG_MAX_WAIT;
    let escrow_bag = loop {
        send_lockdown(stream, &request).await?;
        let resp: plist::Value = recv_lockdown(stream).await?;
        let dict = resp
            .as_dictionary()
            .ok_or_else(|| LockdownError::Protocol("Pair response is not a dictionary".into()))?;
        match dict.get("Error").and_then(plist::Value::as_string) {
            None => {
                break dict
                    .get("EscrowBag")
                    .and_then(plist::Value::as_data)
                    .map(|bytes| bytes.to_vec());
            }
            Some("PairingDialogResponsePending") => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(LockdownError::Protocol(
                        "Pair timed out waiting for user to accept the Trust dialog".into(),
                    ));
                }
                tokio::time::sleep(PAIR_DIALOG_RETRY_INTERVAL).await;
            }
            Some("PasswordProtected") => {
                return Err(LockdownError::Protocol(
                    "Pair failed: device is locked with a passcode; unlock it and retry".into(),
                ));
            }
            Some("UserDeniedPairing") => {
                return Err(LockdownError::Protocol(
                    "Pair failed: user declined the Trust prompt on the device".into(),
                ));
            }
            Some(err) => {
                return Err(LockdownError::Protocol(format!("Pair failed: {err}")));
            }
        }
    };

    Ok(PairedLockdownRecord {
        udid: None,
        device_certificate: certs.device_certificate,
        host_certificate: certs.host_certificate,
        host_private_key: certs.host_private_key,
        root_certificate: certs.root_certificate,
        root_private_key: certs.root_private_key,
        host_id: certs.host_id,
        system_buid: system_buid.to_string(),
        escrow_bag,
        wifi_mac_address: wifi_mac,
    })
}

/// Perform wireless PIN lockdown pairing (`CUPairingCreate` + `GetValueCU` + `PairCU`).
#[cfg(feature = "tunnel")]
pub async fn pair_cu<S>(
    stream: &mut S,
    system_buid: &str,
    host_name: &str,
    pin: &str,
) -> Result<PairedLockdownRecord, LockdownError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    pair_cu_with_pin_provider(stream, system_buid, host_name, || Ok(pin.to_string())).await
}

/// Perform wireless PIN lockdown pairing (`CUPairingCreate` + `GetValueCU` + `PairCU`),
/// invoking `pin_provider` only after M1 succeeds and the device displays its PIN.
#[cfg(feature = "tunnel")]
pub async fn pair_cu_with_pin_provider<S, F>(
    stream: &mut S,
    system_buid: &str,
    host_name: &str,
    pin_provider: F,
) -> Result<PairedLockdownRecord, LockdownError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce() -> Result<String, LockdownError>,
{
    use crate::lockdown::pairing::SrpSession;
    use crate::proto::opack::{self, OpackValue};
    use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
    use rand::RngCore;

    // M1 -> M2
    let mut m1 = TlvBuffer::new();
    m1.push_u8(TLV_METHOD, 0x00);
    m1.push_u8(TLV_STATE, 0x01);
    let m2 = cu_pairing_step(stream, 1, &m1.into_bytes(), 0x02).await?;
    let device_pub = m2
        .get(&TLV_PUBLIC_KEY)
        .ok_or_else(|| LockdownError::Protocol("CUPairingCreate M2 missing public key".into()))?;
    let salt = m2
        .get(&TLV_SALT)
        .ok_or_else(|| LockdownError::Protocol("CUPairingCreate M2 missing salt".into()))?;

    let pin = Zeroizing::new(pin_provider()?.trim().to_string());
    if pin.is_empty() {
        return Err(LockdownError::Protocol(
            "pairing PIN cannot be empty".into(),
        ));
    }
    let srp = SrpSession::with_pin(pin.as_str(), salt, device_pub).map_err(|error| {
        super::error_context::native(std::io::ErrorKind::Other, "compute CU SRP", error)
    })?;

    // M3 -> M4
    let mut m3 = TlvBuffer::new();
    m3.push_u8(TLV_STATE, 0x03);
    m3.push_bytes(TLV_PUBLIC_KEY, &srp.client_public);
    m3.push_bytes(TLV_PROOF, &srp.client_proof);
    let m4 = cu_pairing_step(stream, 0, &m3.into_bytes(), 0x04).await?;
    let server_proof = m4
        .get(&TLV_PROOF)
        .ok_or_else(|| LockdownError::Protocol("CUPairingCreate M4 missing server proof".into()))?;
    if !srp.verify_server_proof(server_proof) {
        return Err(LockdownError::Protocol(
            "device failed to prove knowledge of the pairing PIN".into(),
        ));
    }

    // M5 -> M6
    let setup_key = hkdf_sha512(
        srp.session_key.as_slice(),
        b"Pair-Setup-Encrypt-Salt",
        b"Pair-Setup-Encrypt-Info",
    )?;
    let sign_key = Zeroizing::new(hkdf_sha512(
        srp.session_key.as_slice(),
        b"Pair-Setup-Controller-Sign-Salt",
        b"Pair-Setup-Controller-Sign-Info",
    )?);

    let signing_key = SigningKey::generate(&mut rand::rngs::OsRng);
    let public_key = VerifyingKey::from(&signing_key).to_bytes();
    let account_id = system_buid.as_bytes();
    let mut signed_msg = Zeroizing::new(Vec::with_capacity(
        sign_key.len() + account_id.len() + public_key.len(),
    ));
    signed_msg.extend_from_slice(sign_key.as_slice());
    signed_msg.extend_from_slice(account_id);
    signed_msg.extend_from_slice(&public_key);
    let signature = signing_key.sign(signed_msg.as_slice()).to_bytes();

    let acl = opack::encode(&OpackValue::Dict(vec![
        (
            OpackValue::String("com.apple.ScreenCapture".into()),
            OpackValue::Bool(true),
        ),
        (
            OpackValue::String("com.apple.developer".into()),
            OpackValue::Bool(true),
        ),
    ]))
    .map_err(|error| {
        super::error_context::native(std::io::ErrorKind::Other, "encode CU ACL", error)
    })?;
    let info = opack::encode(&OpackValue::Dict(vec![
        (
            OpackValue::String("accountID".into()),
            OpackValue::String(system_buid.to_string()),
        ),
        (
            OpackValue::String("model".into()),
            OpackValue::String("computer-model".into()),
        ),
        (
            OpackValue::String("name".into()),
            OpackValue::String(host_name.to_string()),
        ),
        (
            OpackValue::String("mac".into()),
            OpackValue::Bytes(vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66]),
        ),
    ]))
    .map_err(|error| {
        super::error_context::native(std::io::ErrorKind::Other, "encode CU info", error)
    })?;

    let mut identity_tlv = TlvBuffer::new();
    identity_tlv.push_bytes(TLV_IDENTIFIER, account_id);
    identity_tlv.push_bytes(TLV_PUBLIC_KEY, &public_key);
    identity_tlv.push_bytes(TLV_SIGNATURE, &signature);
    identity_tlv.push_bytes(TLV_ACL, &acl);
    identity_tlv.push_bytes(TLV_INFO, &info);

    let cipher = ChaCha20Poly1305::new_from_slice(&setup_key).map_err(|error| {
        super::error_context::native(std::io::ErrorKind::InvalidInput, "init CU cipher", error)
    })?;
    let encrypted_m5 = cipher
        .encrypt(
            &cu_msg_nonce(b"PS-Msg05").into(),
            identity_tlv.into_bytes().as_slice(),
        )
        .map_err(|error| {
            super::error_context::native(std::io::ErrorKind::Other, "encrypt CU M5", error)
        })?;
    let mut m5 = TlvBuffer::new();
    m5.push_u8(TLV_STATE, 0x05);
    m5.push_bytes(TLV_ENCRYPTED_DATA, &encrypted_m5);

    let m6 = cu_pairing_step(stream, 0, &m5.into_bytes(), 0x06).await?;
    let encrypted_m6 = m6.get(&TLV_ENCRYPTED_DATA).ok_or_else(|| {
        LockdownError::Protocol("CUPairingCreate M6 missing encrypted data".into())
    })?;
    let _decrypted_m6 = Zeroizing::new(
        cipher
            .decrypt(&cu_msg_nonce(b"PS-Msg06").into(), encrypted_m6.as_ref())
            .map_err(|error| {
                super::error_context::native(
                    std::io::ErrorKind::InvalidData,
                    "authenticate CU M6",
                    error,
                )
            })?,
    );

    let cu_key = srp.session_key;
    let write_key = Zeroizing::new(derive_cu_direction_key(cu_key.as_slice(), b"Write")?);
    let read_key = Zeroizing::new(derive_cu_direction_key(cu_key.as_slice(), b"Read")?);

    // Query DevicePublicKey and optional WiFiAddress via GetValueCU
    let device_pub_pem = {
        let mut req = plist::Dictionary::new();
        req.insert("Key".into(), plist::Value::String("DevicePublicKey".into()));
        let resp = cu_encrypted_call(
            stream,
            "GetValueCU",
            &plist::Value::Dictionary(req),
            write_key.as_slice(),
            read_key.as_slice(),
            || {
                let mut nonce = [0u8; 12];
                rand::thread_rng().fill_bytes(&mut nonce);
                nonce
            },
        )
        .await?;
        match resp.get("Value") {
            Some(plist::Value::Data(data)) => data.clone(),
            other => {
                return Err(LockdownError::Protocol(format!(
                    "GetValueCU DevicePublicKey: expected Data, got {other:?}"
                )));
            }
        }
    };

    let wifi_mac = {
        let mut req = plist::Dictionary::new();
        req.insert("Key".into(), plist::Value::String("WiFiAddress".into()));
        cu_encrypted_call(
            stream,
            "GetValueCU",
            &plist::Value::Dictionary(req),
            write_key.as_slice(),
            read_key.as_slice(),
            || {
                let mut nonce = [0u8; 12];
                rand::thread_rng().fill_bytes(&mut nonce);
                nonce
            },
        )
        .await
        .ok()
        .and_then(|resp| {
            resp.get("Value")
                .and_then(plist::Value::as_string)
                .map(ToOwned::to_owned)
        })
    };

    let certs = cert_gen::generate_pairing_certs(&device_pub_pem)?;
    let pair_cu_payload = build_pair_cu_payload(
        &certs.device_certificate,
        &certs.host_certificate,
        &certs.root_certificate,
        &certs.host_id,
        system_buid,
    );
    let reply = cu_encrypted_call(
        stream,
        "PairCU",
        &pair_cu_payload,
        write_key.as_slice(),
        read_key.as_slice(),
        || {
            let mut nonce = [0u8; 12];
            rand::thread_rng().fill_bytes(&mut nonce);
            nonce
        },
    )
    .await?;

    if let Some(error) = reply.get("Error").and_then(plist::Value::as_string) {
        return Err(LockdownError::Protocol(format!("PairCU failed: {error}")));
    }
    let escrow_bag = reply
        .get("EscrowBag")
        .and_then(plist::Value::as_data)
        .map(|bytes| bytes.to_vec());
    let udid = reply
        .get("UDID")
        .and_then(plist::Value::as_string)
        .map(ToOwned::to_owned);

    Ok(PairedLockdownRecord {
        udid,
        device_certificate: certs.device_certificate,
        host_certificate: certs.host_certificate,
        host_private_key: certs.host_private_key,
        root_certificate: certs.root_certificate,
        root_private_key: certs.root_private_key,
        host_id: certs.host_id,
        system_buid: system_buid.to_string(),
        escrow_bag,
        wifi_mac_address: wifi_mac,
    })
}

#[cfg(feature = "tunnel")]
async fn cu_pairing_step<S>(
    stream: &mut S,
    flags: u8,
    payload: &[u8],
    expected_state: u8,
) -> Result<std::collections::HashMap<u8, bytes::Bytes>, LockdownError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let req = build_cu_pairing_create_request(flags, payload);
    send_lockdown(stream, &req).await?;
    let resp: plist::Value = recv_lockdown(stream).await?;
    let dict = resp.as_dictionary().ok_or_else(|| {
        LockdownError::Protocol("CUPairingCreate response is not a dictionary".into())
    })?;
    if let Some(err) = dict.get("Error").and_then(plist::Value::as_string) {
        return Err(LockdownError::Protocol(format!(
            "CUPairingCreate failed: {err}"
        )));
    }
    let tlv_bytes = dict
        .get("ExtendedResponse")
        .and_then(plist::Value::as_dictionary)
        .and_then(|ext| ext.get("Payload"))
        .and_then(plist::Value::as_data)
        .ok_or_else(|| {
            LockdownError::Protocol(
                "CUPairingCreate response missing ExtendedResponse.Payload".into(),
            )
        })?;
    let fields = TlvBuffer::decode(tlv_bytes);
    if let Some(err) = fields.get(&TLV_ERROR) {
        return Err(LockdownError::Protocol(
            describe_pairing_tlv_error(err.first().copied()).to_string(),
        ));
    }
    let state = fields.get(&TLV_STATE).and_then(|v| v.first().copied());
    if state != Some(expected_state) {
        return Err(LockdownError::Protocol(format!(
            "unexpected CUPairingCreate state: expected {expected_state}, got {state:?}"
        )));
    }
    Ok(fields)
}

#[cfg(any(feature = "tunnel", test))]
async fn cu_encrypted_call<S>(
    stream: &mut S,
    request_name: &str,
    payload: &plist::Value,
    write_key: &[u8],
    read_key: &[u8],
    mut make_nonce: impl FnMut() -> [u8; 12],
) -> Result<plist::Dictionary, LockdownError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut plaintext = Zeroizing::new(Vec::new());
    plist::to_writer_binary(&mut *plaintext, payload).map_err(|error| {
        super::error_context::native(
            std::io::ErrorKind::InvalidInput,
            "encode CU binary plist payload",
            error,
        )
    })?;
    let write_cipher = ChaCha20Poly1305::new_from_slice(write_key).map_err(|error| {
        super::error_context::native(
            std::io::ErrorKind::InvalidInput,
            "init CU write cipher",
            error,
        )
    })?;
    let nonce = make_nonce();
    let encrypted = write_cipher
        .encrypt(&nonce.into(), plaintext.as_slice())
        .map_err(|error| {
            super::error_context::native(std::io::ErrorKind::Other, "encrypt CU request", error)
        })?;
    let req = build_cu_encrypted_request(request_name, &encrypted, &nonce);
    send_lockdown(stream, &req).await?;

    let resp: plist::Value = recv_lockdown(stream).await?;
    let dict = resp.as_dictionary().ok_or_else(|| {
        LockdownError::Protocol(format!("{request_name} response is not a dictionary"))
    })?;
    if let Some(err) = dict.get("Error").and_then(plist::Value::as_string) {
        return Err(LockdownError::Protocol(format!(
            "{request_name} failed: {err}"
        )));
    }
    let resp_payload = dict
        .get("Payload")
        .and_then(plist::Value::as_data)
        .ok_or_else(|| LockdownError::Protocol(format!("{request_name} missing Payload")))?;
    let resp_nonce = dict
        .get("Nonce")
        .and_then(plist::Value::as_data)
        .filter(|n| n.len() >= 12)
        .ok_or_else(|| LockdownError::Protocol(format!("{request_name} missing 12-byte Nonce")))?;
    let resp_nonce: [u8; 12] = resp_nonce[..12].try_into().expect("checked length >= 12");
    let read_cipher = ChaCha20Poly1305::new_from_slice(read_key).map_err(|error| {
        super::error_context::native(
            std::io::ErrorKind::InvalidInput,
            "init CU read cipher",
            error,
        )
    })?;
    let decrypted = Zeroizing::new(
        read_cipher
            .decrypt(&resp_nonce.into(), resp_payload)
            .map_err(|error| {
                super::error_context::native(
                    std::io::ErrorKind::InvalidData,
                    "decrypt CU response",
                    error,
                )
            })?,
    );
    let parsed: plist::Value = plist::from_bytes(decrypted.as_slice()).map_err(|error| {
        super::error_context::native(
            std::io::ErrorKind::InvalidData,
            "decode CU binary plist response",
            error,
        )
    })?;
    parsed.into_dictionary().ok_or_else(|| {
        LockdownError::Protocol(format!("{request_name} inner plist is not a dictionary"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic_pair_request_contains_certs_and_excludes_private_keys() {
        let req = build_classic_pair_request(
            b"dev-cert",
            b"host-cert",
            b"root-cert",
            "HOST-1",
            "BUID-1",
            Some("aa:bb:cc:dd:ee:ff"),
            "test-host",
        );
        let dict = req.as_dictionary().unwrap();
        assert_eq!(dict["Request"].as_string(), Some("Pair"));
        assert_eq!(dict["ProtocolVersion"].as_string(), Some("2"));
        assert_eq!(dict["HostName"].as_string(), Some("test-host"));
        assert_eq!(
            dict["PairingOptions"].as_dictionary().unwrap()["ExtendedPairingErrors"].as_boolean(),
            Some(true)
        );
        let pr = dict["PairRecord"].as_dictionary().unwrap();
        assert_eq!(
            pr["DeviceCertificate"].as_data(),
            Some(b"dev-cert".as_slice())
        );
        assert_eq!(
            pr["HostCertificate"].as_data(),
            Some(b"host-cert".as_slice())
        );
        assert_eq!(
            pr["RootCertificate"].as_data(),
            Some(b"root-cert".as_slice())
        );
        assert_eq!(pr["HostID"].as_string(), Some("HOST-1"));
        assert_eq!(pr["SystemBUID"].as_string(), Some("BUID-1"));
        assert_eq!(pr["WiFiMACAddress"].as_string(), Some("aa:bb:cc:dd:ee:ff"));
        assert!(!pr.contains_key("HostPrivateKey"));
        assert!(!pr.contains_key("RootPrivateKey"));
    }

    #[test]
    fn pair_cu_payload_and_encrypted_envelope_match_upstream_shape() {
        let payload = build_pair_cu_payload(b"dev", b"host", b"root", "H", "B");
        let dict = payload.as_dictionary().unwrap();
        let pr = dict["PairRecord"].as_dictionary().unwrap();
        assert_eq!(pr["HostID"].as_string(), Some("H"));
        assert_eq!(pr["SystemBUID"].as_string(), Some("B"));
        assert!(!pr.contains_key("HostPrivateKey"));
        assert_eq!(
            dict["PairingOptions"].as_dictionary().unwrap()["ExtendedPairingErrors"].as_boolean(),
            Some(true)
        );

        let nonce = [0x11u8; 12];
        let env = build_cu_encrypted_request("PairCU", b"cipher", &nonce);
        let env_dict = env.as_dictionary().unwrap();
        assert_eq!(env_dict["Request"].as_string(), Some("PairCU"));
        assert_eq!(env_dict["ProtocolVersion"].as_unsigned_integer(), Some(2));
        assert_eq!(env_dict["Payload"].as_data(), Some(b"cipher".as_slice()));
        assert_eq!(env_dict["Nonce"].as_data(), Some(nonce.as_slice()));
    }

    #[test]
    fn cu_pairing_create_request_sets_flags_and_tlv_payload() {
        let req = build_cu_pairing_create_request(1, &[0x00, 0x01, 0x00, 0x06, 0x01, 0x01]);
        let dict = req.as_dictionary().unwrap();
        assert_eq!(dict["Request"].as_string(), Some("CUPairingCreate"));
        assert_eq!(dict["Flags"].as_unsigned_integer(), Some(1));
        assert_eq!(dict["ProtocolVersion"].as_unsigned_integer(), Some(2));
        assert_eq!(
            dict["Payload"].as_data(),
            Some(&[0x00, 0x01, 0x00, 0x06, 0x01, 0x01][..])
        );
    }

    #[test]
    fn cu_direction_keys_differ_between_read_and_write() {
        let write_key = derive_cu_direction_key(&[0x42; 64], b"Write").unwrap();
        let read_key = derive_cu_direction_key(&[0x42; 64], b"Read").unwrap();
        assert_ne!(write_key, read_key);
    }

    #[test]
    fn paired_lockdown_record_debug_redacts_secrets_and_udid() {
        let record = PairedLockdownRecord {
            udid: Some("secret-udid-12345".into()),
            device_certificate: b"secret-dev-cert".to_vec(),
            host_certificate: b"secret-host-cert".to_vec(),
            host_private_key: Zeroizing::new(b"secret-host-key".to_vec()),
            root_certificate: b"secret-root-cert".to_vec(),
            root_private_key: Zeroizing::new(b"secret-root-key".to_vec()),
            host_id: "secret-host-id".into(),
            system_buid: "secret-buid".into(),
            escrow_bag: Some(b"secret-escrow".to_vec()),
            wifi_mac_address: Some("aa:bb:cc:dd:ee:ff".into()),
        };
        let rendered = format!("{record:?} {record:#?}");
        for secret in [
            "secret-udid-12345",
            "secret-dev-cert",
            "secret-host-cert",
            "secret-host-key",
            "secret-root-cert",
            "secret-root-key",
            "secret-host-id",
            "secret-buid",
            "secret-escrow",
            "aa:bb:cc:dd:ee:ff",
        ] {
            assert!(!rendered.contains(secret));
        }
    }

    #[tokio::test]
    async fn cu_encrypted_call_roundtrips_binary_plist() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let write_key = derive_cu_direction_key(&[0x55; 64], b"Write").unwrap();
        let read_key = derive_cu_direction_key(&[0x55; 64], b"Read").unwrap();
        let peer_write = write_key;
        let peer_read = read_key;

        let peer = tokio::spawn(async move {
            let req: plist::Value = recv_lockdown(&mut server).await.unwrap();
            let dict = req.as_dictionary().unwrap();
            assert_eq!(dict["Request"].as_string(), Some("PairCU"));
            let nonce: [u8; 12] = dict["Nonce"].as_data().unwrap().try_into().unwrap();
            let plain = ChaCha20Poly1305::new_from_slice(&peer_write)
                .unwrap()
                .decrypt(&nonce.into(), dict["Payload"].as_data().unwrap())
                .unwrap();
            let inner: plist::Value = plist::from_bytes(&plain).unwrap();
            assert_eq!(
                inner.as_dictionary().unwrap()["PairRecord"]
                    .as_dictionary()
                    .unwrap()["HostID"]
                    .as_string(),
                Some("H-ID")
            );

            let mut reply_dict = plist::Dictionary::new();
            reply_dict.insert("UDID".into(), plist::Value::String("TEST-UDID".into()));
            reply_dict.insert("EscrowBag".into(), plist::Value::Data(b"escrow".to_vec()));
            let mut reply_bytes = Vec::new();
            plist::to_writer_binary(&mut reply_bytes, &plist::Value::Dictionary(reply_dict))
                .unwrap();
            let reply_nonce = [0x22u8; 12];
            let reply_ct = ChaCha20Poly1305::new_from_slice(&peer_read)
                .unwrap()
                .encrypt(&reply_nonce.into(), reply_bytes.as_slice())
                .unwrap();
            let mut envelope = plist::Dictionary::new();
            envelope.insert("Payload".into(), plist::Value::Data(reply_ct));
            envelope.insert("Nonce".into(), plist::Value::Data(reply_nonce.to_vec()));
            send_lockdown(&mut server, &plist::Value::Dictionary(envelope))
                .await
                .unwrap();
        });

        let payload = build_pair_cu_payload(b"d", b"h", b"r", "H-ID", "B-ID");
        let reply = cu_encrypted_call(
            &mut client,
            "PairCU",
            &payload,
            &write_key,
            &read_key,
            || [0x33u8; 12],
        )
        .await
        .unwrap();
        peer.await.unwrap();
        assert_eq!(reply["UDID"].as_string(), Some("TEST-UDID"));
        assert_eq!(reply["EscrowBag"].as_data(), Some(b"escrow".as_slice()));
    }
}
