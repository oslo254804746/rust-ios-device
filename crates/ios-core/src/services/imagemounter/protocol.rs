//! Wire protocol for `com.apple.mobile.mobile_image_mounter`.
//!
//! Commands: LookupImage, ReceiveBytes, MountImage, QueryPersonalizationIdentifiers,
//!           QueryPersonalizationManifest (QueryNonce), Hangup
//!
//! Reference: go-ios/ios/imagemounter/imagemounter.go

use std::collections::HashMap;

use plist::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const SERVICE_NAME: &str = "com.apple.mobile.mobile_image_mounter";

service_error!(
    ImageMounterError,
    #[error("device error: {0}")]
    DeviceError(String),
    #[error("TSS error: {0}")]
    Tss(String),
    #[error("download error: {0}")]
    Download(String),
);

/// High-level image mounter client.
pub struct ImageMounterClient<S> {
    stream: S,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> ImageMounterClient<S> {
    pub fn new(stream: S) -> Self {
        Self { stream }
    }

    /// Return raw mounted image entries reported by mobile_image_mounter.
    pub async fn copy_devices(&mut self) -> Result<Vec<plist::Dictionary>, ImageMounterError> {
        let req = plist::Dictionary::from_iter([(
            "Command".to_string(),
            Value::String("CopyDevices".into()),
        )]);
        send_plist(&mut self.stream, &Value::Dictionary(req)).await?;
        let resp = recv_plist(&mut self.stream).await?;
        check_error(&resp)?;

        match resp.get("EntryList") {
            Some(Value::Array(items)) => items
                .iter()
                .map(|value| {
                    value.as_dictionary().cloned().ok_or_else(|| {
                        ImageMounterError::Protocol("CopyDevices entry was not a dictionary".into())
                    })
                })
                .collect(),
            None => Ok(Vec::new()),
            Some(_) => Err(ImageMounterError::Protocol(
                "CopyDevices EntryList had unexpected type".into(),
            )),
        }
    }

    /// Check if a developer image is already mounted.
    pub async fn is_image_mounted(&mut self) -> Result<bool, ImageMounterError> {
        if !self.lookup_image_signatures("Developer").await?.is_empty()
            || !self
                .lookup_image_signatures("Personalized")
                .await?
                .is_empty()
        {
            return Ok(true);
        }
        let entries = match self.copy_devices().await {
            Ok(entries) => entries,
            Err(err) if is_copy_devices_unsupported(&err) => return Ok(false),
            Err(err) => return Err(err),
        };
        Ok(entries.iter().any(|entry| {
            device_entry_matches_image_type(entry, "Developer")
                || device_entry_matches_image_type(entry, "Personalized")
        }))
    }

    /// Check whether an image of the given type is mounted, falling back to
    /// `CopyDevices` when `LookupImage` returns no signatures.
    pub async fn is_image_type_mounted(
        &mut self,
        image_type: &str,
    ) -> Result<bool, ImageMounterError> {
        if !self.lookup_image_signatures(image_type).await?.is_empty() {
            return Ok(true);
        }
        let entries = match self.copy_devices().await {
            Ok(entries) => entries,
            Err(err) if is_copy_devices_unsupported(&err) => return Ok(false),
            Err(err) => return Err(err),
        };
        Ok(entries
            .iter()
            .any(|entry| device_entry_matches_image_type(entry, image_type)))
    }

    /// Return mounted image signatures for an image type.
    pub async fn lookup_image_signatures(
        &mut self,
        image_type: &str,
    ) -> Result<Vec<Vec<u8>>, ImageMounterError> {
        let resp = self.lookup_image_response(image_type).await?;
        check_error(&resp)?;
        Ok(parse_image_signatures(&resp)?.unwrap_or_default())
    }

    /// Observe LookupImage signatures without interpreting missing metadata.
    ///
    /// `None` means `ImageSignature` was omitted. An explicit empty array is
    /// `Some(Vec::new())`; data and data arrays preserve their bytes. Invalid
    /// types remain protocol errors. Signatures alone do not prove that a DDI
    /// is mounted or usable; some personalized images omit mounted signatures.
    /// The legacy lookup still defaults an absent field to an empty vector.
    /// Checked queries reject a non-string `Error` field as malformed protocol;
    /// the legacy query retains its historical opaque device-error behavior.
    pub async fn lookup_image_signatures_checked(
        &mut self,
        image_type: &str,
    ) -> Result<Option<Vec<Vec<u8>>>, ImageMounterError> {
        let resp = self.lookup_image_response(image_type).await?;
        check_error_checked(&resp)?;
        parse_image_signatures(&resp)
    }

    async fn lookup_image_response(
        &mut self,
        image_type: &str,
    ) -> Result<plist::Dictionary, ImageMounterError> {
        let req = plist::Dictionary::from_iter([
            ("Command".to_string(), Value::String("LookupImage".into())),
            ("ImageType".to_string(), Value::String(image_type.into())),
        ]);
        send_plist(&mut self.stream, &Value::Dictionary(req)).await?;
        recv_plist(&mut self.stream).await
    }

    /// Mount a standard (pre-iOS 17) developer disk image.
    ///
    /// `image_bytes`: the DeveloperDiskImage.dmg contents
    /// `signature`: the DeveloperDiskImage.dmg.signature contents
    pub async fn mount_standard(
        &mut self,
        image_bytes: &[u8],
        signature: &[u8],
    ) -> Result<(), ImageMounterError> {
        // 1. Upload image via ReceiveBytes
        self.upload_image(image_bytes, signature).await?;

        // 2. Mount
        let mount_req = plist::Dictionary::from_iter([
            ("Command".to_string(), Value::String("MountImage".into())),
            ("ImageType".to_string(), Value::String("Developer".into())),
            (
                "ImagePath".to_string(),
                Value::String("/private/var/mobile/Media/PublicStaging/staging.dimage".into()),
            ),
            (
                "ImageSignature".to_string(),
                Value::Data(signature.to_vec()),
            ),
        ]);
        send_plist(&mut self.stream, &Value::Dictionary(mount_req)).await?;
        let resp = recv_plist(&mut self.stream).await?;
        check_error(&resp)?;
        Ok(())
    }

    /// Mount a personalized (iOS 17+) developer disk image.
    ///
    /// `trustcache`: the trust cache data
    /// `build_manifest`: the BuildManifest.plist bytes
    /// `image_bytes`: the personalized disk image
    /// `ticket`: the TSS ticket (ApImg4Ticket)
    pub async fn mount_personalized(
        &mut self,
        trustcache: &[u8],
        _build_manifest: &[u8],
        image_bytes: &[u8],
        ticket: &[u8],
    ) -> Result<(), ImageMounterError> {
        // 1. Query personalization identifiers
        let ids = self.query_personalization_identifiers().await?;
        tracing::debug!(fields = ids.len(), "personalization identifiers received");

        // 2. Query nonce
        let nonce = self.query_nonce().await?;
        tracing::debug!("personalization nonce: {} bytes", nonce.len());

        // 3. Upload image
        self.upload_personalized_image(image_bytes, ticket).await?;

        // 4. Mount with ticket
        let mount_req = plist::Dictionary::from_iter([
            ("Command".to_string(), Value::String("MountImage".into())),
            (
                "ImageType".to_string(),
                Value::String("Personalized".into()),
            ),
            ("ImageSignature".to_string(), Value::Data(ticket.to_vec())),
            (
                "ImageTrustCache".to_string(),
                Value::Data(trustcache.to_vec()),
            ),
        ]);
        send_plist(&mut self.stream, &Value::Dictionary(mount_req)).await?;
        let resp = recv_plist(&mut self.stream).await?;
        check_error(&resp)?;
        Ok(())
    }

    /// Query personalization identifiers (board ID, chip ID, etc.)
    pub async fn query_personalization_identifiers(
        &mut self,
    ) -> Result<HashMap<String, Value>, ImageMounterError> {
        self.query_personalization_identifiers_with_type("DeveloperDiskImage")
            .await
    }

    /// Query personalization identifiers for a specific personalized image type.
    pub async fn query_personalization_identifiers_with_type(
        &mut self,
        personalized_image_type: &str,
    ) -> Result<HashMap<String, Value>, ImageMounterError> {
        let req = plist::Dictionary::from_iter([
            (
                "Command".to_string(),
                Value::String("QueryPersonalizationIdentifiers".into()),
            ),
            (
                "PersonalizedImageType".to_string(),
                Value::String(personalized_image_type.into()),
            ),
        ]);
        send_plist(&mut self.stream, &Value::Dictionary(req)).await?;
        let resp = recv_plist(&mut self.stream).await?;
        check_error(&resp)?;

        let ids = resp
            .get("PersonalizationIdentifiers")
            .and_then(|v| v.as_dictionary())
            .ok_or_else(|| {
                ImageMounterError::Protocol("missing PersonalizationIdentifiers".into())
            })?;

        Ok(ids.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }

    /// Query the personalization manifest associated with a mounted personalized image.
    pub async fn query_personalization_manifest(
        &mut self,
        personalized_image_type: &str,
        image_signature: &[u8],
    ) -> Result<Vec<u8>, ImageMounterError> {
        let req = plist::Dictionary::from_iter([
            (
                "Command".to_string(),
                Value::String("QueryPersonalizationManifest".into()),
            ),
            (
                "PersonalizedImageType".to_string(),
                Value::String(personalized_image_type.into()),
            ),
            (
                "ImageType".to_string(),
                Value::String(personalized_image_type.into()),
            ),
            (
                "ImageSignature".to_string(),
                Value::Data(image_signature.to_vec()),
            ),
        ]);
        send_plist(&mut self.stream, &Value::Dictionary(req)).await?;
        let resp = recv_plist(&mut self.stream).await?;
        check_error(&resp)?;

        let manifest = resp
            .get("ImageSignature")
            .and_then(|v| v.as_data())
            .ok_or_else(|| ImageMounterError::Protocol("missing ImageSignature".into()))?;

        Ok(manifest.to_vec())
    }

    /// Query the personalization nonce.
    pub async fn query_nonce(&mut self) -> Result<Vec<u8>, ImageMounterError> {
        self.query_nonce_with_type("DeveloperDiskImage").await
    }

    /// Query the personalization nonce for a specific personalized image type.
    pub async fn query_nonce_with_type(
        &mut self,
        personalized_image_type: &str,
    ) -> Result<Vec<u8>, ImageMounterError> {
        let req = plist::Dictionary::from_iter([
            ("Command".to_string(), Value::String("QueryNonce".into())),
            (
                "PersonalizedImageType".to_string(),
                Value::String(personalized_image_type.into()),
            ),
        ]);
        send_plist(&mut self.stream, &Value::Dictionary(req)).await?;
        let resp = recv_plist(&mut self.stream).await?;
        check_error(&resp)?;

        let nonce = resp
            .get("PersonalizationNonce")
            .and_then(|v| v.as_data())
            .ok_or_else(|| ImageMounterError::Protocol("missing PersonalizationNonce".into()))?;

        Ok(nonce.to_vec())
    }

    /// Query whether developer mode is enabled on the device.
    pub async fn query_developer_mode_status(&mut self) -> Result<bool, ImageMounterError> {
        let resp = self.query_developer_mode_response().await?;
        check_error(&resp)?;
        Ok(resp
            .get("DeveloperModeStatus")
            .and_then(|v| v.as_boolean())
            .unwrap_or(false))
    }

    /// Query Developer Mode without treating an absent status as disabled.
    ///
    /// `None` means the response omitted `DeveloperModeStatus`; an explicit
    /// boolean remains `Some(true)` or `Some(false)`. A present non-boolean is
    /// malformed protocol data. This does not infer support from an OS version
    /// or change the legacy query's absent/non-boolean default.
    /// A present non-string `Error` field is also a protocol error here, while
    /// the legacy query keeps its historical opaque device-error behavior.
    pub async fn query_developer_mode_status_checked(
        &mut self,
    ) -> Result<Option<bool>, ImageMounterError> {
        let resp = self.query_developer_mode_response().await?;
        check_error_checked(&resp)?;
        match resp.get("DeveloperModeStatus") {
            None => Ok(None),
            Some(Value::Boolean(enabled)) => Ok(Some(*enabled)),
            Some(_) => Err(ImageMounterError::Protocol(
                "QueryDeveloperModeStatus status was not a boolean".into(),
            )),
        }
    }

    async fn query_developer_mode_response(
        &mut self,
    ) -> Result<plist::Dictionary, ImageMounterError> {
        let req = plist::Dictionary::from_iter([(
            "Command".to_string(),
            Value::String("QueryDeveloperModeStatus".into()),
        )]);
        send_plist(&mut self.stream, &Value::Dictionary(req)).await?;
        recv_plist(&mut self.stream).await
    }

    /// Unmount a mounted image at a mount path such as `/Developer` or `/System/Developer`.
    pub async fn unmount_image(&mut self, mount_path: &str) -> Result<(), ImageMounterError> {
        let req = plist::Dictionary::from_iter([
            ("Command".to_string(), Value::String("UnmountImage".into())),
            ("MountPath".to_string(), Value::String(mount_path.into())),
        ]);
        send_plist(&mut self.stream, &Value::Dictionary(req)).await?;
        let resp = recv_plist(&mut self.stream).await?;
        check_error(&resp)?;
        Ok(())
    }

    async fn upload_image(
        &mut self,
        image_bytes: &[u8],
        signature: &[u8],
    ) -> Result<(), ImageMounterError> {
        let req = plist::Dictionary::from_iter([
            ("Command".to_string(), Value::String("ReceiveBytes".into())),
            ("ImageType".to_string(), Value::String("Developer".into())),
            (
                "ImageSize".to_string(),
                Value::Integer((image_bytes.len() as i64).into()),
            ),
            (
                "ImageSignature".to_string(),
                Value::Data(signature.to_vec()),
            ),
        ]);
        send_plist(&mut self.stream, &Value::Dictionary(req)).await?;
        let resp = recv_plist(&mut self.stream).await?;

        let status = resp.get("Status").and_then(|v| v.as_string()).unwrap_or("");

        if status == "ReceiveBytesAck" {
            // Device wants the image bytes
            self.stream.write_all(image_bytes).await?;
            self.stream.flush().await?;
            let resp2 = recv_plist(&mut self.stream).await?;
            check_error(&resp2)?;
        } else {
            check_error(&resp)?;
        }
        Ok(())
    }

    async fn upload_personalized_image(
        &mut self,
        image_bytes: &[u8],
        ticket: &[u8],
    ) -> Result<(), ImageMounterError> {
        let req = plist::Dictionary::from_iter([
            ("Command".to_string(), Value::String("ReceiveBytes".into())),
            (
                "ImageType".to_string(),
                Value::String("Personalized".into()),
            ),
            (
                "ImageSize".to_string(),
                Value::Integer((image_bytes.len() as i64).into()),
            ),
            ("ImageSignature".to_string(), Value::Data(ticket.to_vec())),
        ]);
        send_plist(&mut self.stream, &Value::Dictionary(req)).await?;
        let resp = recv_plist(&mut self.stream).await?;

        let status = resp.get("Status").and_then(|v| v.as_string()).unwrap_or("");

        if status == "ReceiveBytesAck" {
            self.stream.write_all(image_bytes).await?;
            self.stream.flush().await?;
            let resp2 = recv_plist(&mut self.stream).await?;
            check_error(&resp2)?;
        } else {
            check_error(&resp)?;
        }
        Ok(())
    }

    /// Send Hangup to close the session.
    pub async fn hangup(&mut self) -> Result<(), ImageMounterError> {
        let req =
            plist::Dictionary::from_iter([("Command".to_string(), Value::String("Hangup".into()))]);
        send_plist(&mut self.stream, &Value::Dictionary(req)).await?;
        Ok(())
    }
}

fn parse_image_signatures(
    resp: &plist::Dictionary,
) -> Result<Option<Vec<Vec<u8>>>, ImageMounterError> {
    match resp.get("ImageSignature") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|value| {
                value.as_data().map(|bytes| bytes.to_vec()).ok_or_else(|| {
                    ImageMounterError::Protocol(
                        "LookupImage ImageSignature entry was not data".into(),
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(Value::Data(bytes)) => Ok(Some(vec![bytes.clone()])),
        None => Ok(None),
        Some(_) => Err(ImageMounterError::Protocol(
            "LookupImage ImageSignature had unexpected type".into(),
        )),
    }
}

pub(crate) fn is_copy_devices_unsupported(err: &ImageMounterError) -> bool {
    match err {
        ImageMounterError::DeviceError(msg) => {
            matches!(
                msg.as_str(),
                "UnknownCommand" | "InvalidCommand" | "CommandNotSupported" | "UnsupportedCommand"
            ) || {
                let lower = msg.to_ascii_lowercase();
                lower.contains("unknown command")
                    || lower.contains("invalid command")
                    || lower.contains("not supported")
            }
        }
        _ => false,
    }
}

pub(crate) fn device_entry_matches_image_type(entry: &plist::Dictionary, image_type: &str) -> bool {
    if entry.get("IsMounted").and_then(Value::as_boolean) == Some(false) {
        return false;
    }
    let disk_image_type = entry.get("DiskImageType").and_then(Value::as_string);
    let entry_image_type = entry.get("ImageType").and_then(Value::as_string);
    let personalized_image_type = entry
        .get("PersonalizedImageType")
        .and_then(Value::as_string);
    let mounted_path = entry
        .get("MountedPath")
        .or_else(|| entry.get("MountPath"))
        .and_then(Value::as_string);
    let has_signature = entry
        .get("ImageSignature")
        .and_then(Value::as_data)
        .is_some_and(|sig| !sig.is_empty());

    if disk_image_type == Some(image_type)
        || entry_image_type == Some(image_type)
        || personalized_image_type == Some(image_type)
        || (image_type == "Personalized" && personalized_image_type == Some("DeveloperDiskImage"))
    {
        return true;
    }

    if matches!(image_type, "Personalized" | "Cryptex") && mounted_path == Some("/System/Developer")
    {
        return true;
    }

    let has_explicit_type = disk_image_type.is_some()
        || entry_image_type.is_some()
        || personalized_image_type.is_some();
    if !has_explicit_type {
        return has_signature;
    }

    false
}

fn check_error_checked(resp: &plist::Dictionary) -> Result<(), ImageMounterError> {
    if resp
        .get("Error")
        .is_some_and(|value| value.as_string().is_none())
    {
        return Err(ImageMounterError::Protocol(
            "image mounter Error was not a string".into(),
        ));
    }
    check_error(resp)
}

fn check_error(resp: &plist::Dictionary) -> Result<(), ImageMounterError> {
    if let Some(err) = resp.get("Error") {
        let msg = err.as_string().unwrap_or("unknown error");
        return Err(ImageMounterError::DeviceError(msg.to_string()));
    }
    Ok(())
}

// ── plist framing (4-byte BE length prefix) ──────────────────────────────────

async fn send_plist<S: AsyncWrite + Unpin>(
    stream: &mut S,
    value: &Value,
) -> Result<(), ImageMounterError> {
    let mut buf = Vec::new();
    plist::to_writer_xml(&mut buf, value)?;
    stream.write_all(&(buf.len() as u32).to_be_bytes()).await?;
    stream.write_all(&buf).await?;
    stream.flush().await?;
    Ok(())
}

async fn recv_plist<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> Result<plist::Dictionary, ImageMounterError> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    const MAX_PLIST_SIZE: usize = 4 * 1024 * 1024;
    if len > MAX_PLIST_SIZE {
        return Err(ImageMounterError::Protocol(format!(
            "plist length {len} exceeds maximum of {MAX_PLIST_SIZE}"
        )));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    let val: plist::Value = plist::from_bytes(&buf)?;
    val.into_dictionary()
        .ok_or_else(|| ImageMounterError::Protocol("expected plist dictionary".into()))
}

#[cfg(test)]
mod tests {
    use crate::test_util::MockStream;

    use super::*;

    #[tokio::test]
    async fn query_developer_mode_status_roundtrips_boolean() {
        let response = Value::Dictionary(plist::Dictionary::from_iter([(
            "DeveloperModeStatus".to_string(),
            Value::Boolean(true),
        )]));
        let mut stream = MockStream::with_response(response);
        let mut client = ImageMounterClient::new(&mut stream);

        let enabled = client.query_developer_mode_status().await.unwrap();
        assert!(enabled);

        let len = u32::from_be_bytes(stream.written[..4].try_into().unwrap()) as usize;
        let payload = &stream.written[4..4 + len];
        let dict: plist::Dictionary = plist::from_bytes(payload).unwrap();
        assert_eq!(
            dict.get("Command").and_then(|v| v.as_string()),
            Some("QueryDeveloperModeStatus")
        );
    }

    #[tokio::test]
    async fn checked_developer_mode_distinguishes_missing_and_explicit_booleans() {
        for expected in [None, Some(false), Some(true)] {
            let mut response = plist::Dictionary::new();
            if let Some(enabled) = expected {
                response.insert("DeveloperModeStatus".into(), Value::Boolean(enabled));
            }
            let mut stream = MockStream::with_response(Value::Dictionary(response));
            let actual = ImageMounterClient::new(&mut stream)
                .query_developer_mode_status_checked()
                .await
                .unwrap();
            assert_eq!(actual, expected);
            let request: plist::Dictionary = plist::from_bytes(&stream.written[4..]).unwrap();
            assert_eq!(request.len(), 1);
            assert_eq!(
                request["Command"].as_string(),
                Some("QueryDeveloperModeStatus")
            );
        }
    }

    #[tokio::test]
    async fn checked_developer_mode_rejects_malformed_but_preserves_legacy_default() {
        let response = Value::Dictionary(plist::Dictionary::from_iter([(
            "DeveloperModeStatus",
            Value::String("owned-private-malformed-status".into()),
        )]));
        let mut checked = MockStream::with_response(response.clone());
        let error = ImageMounterClient::new(&mut checked)
            .query_developer_mode_status_checked()
            .await
            .unwrap_err();
        assert_eq!(crate::classify_error(&error), crate::ErrorClass::Protocol);
        assert!(!format!("{error} {error:?}").contains("owned-private"));
        let mut legacy = MockStream::with_response(response);
        assert!(!ImageMounterClient::new(&mut legacy)
            .query_developer_mode_status()
            .await
            .unwrap());
        let mut missing = MockStream::with_response(Value::Dictionary(plist::Dictionary::new()));
        assert!(!ImageMounterClient::new(&mut missing)
            .query_developer_mode_status()
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn lookup_image_signatures_roundtrips_data_array() {
        let response = Value::Dictionary(plist::Dictionary::from_iter([(
            "ImageSignature".to_string(),
            Value::Array(vec![Value::Data(vec![0xde, 0xad, 0xbe, 0xef])]),
        )]));
        let mut stream = MockStream::with_response(response);
        let mut client = ImageMounterClient::new(&mut stream);

        let signatures = client.lookup_image_signatures("Developer").await.unwrap();
        assert_eq!(signatures, vec![vec![0xde, 0xad, 0xbe, 0xef]]);

        let len = u32::from_be_bytes(stream.written[..4].try_into().unwrap()) as usize;
        let payload = &stream.written[4..4 + len];
        let dict: plist::Dictionary = plist::from_bytes(payload).unwrap();
        assert_eq!(
            dict.get("Command").and_then(|v| v.as_string()),
            Some("LookupImage")
        );
        assert_eq!(
            dict.get("ImageType").and_then(|v| v.as_string()),
            Some("Developer")
        );
    }

    #[tokio::test]
    async fn checked_image_signatures_distinguish_missing_empty_and_data() {
        for (field, expected) in [
            (None, None),
            (Some(Value::Array(vec![])), Some(vec![])),
            (Some(Value::Data(vec![1, 2])), Some(vec![vec![1, 2]])),
        ] {
            let mut response = plist::Dictionary::new();
            if let Some(field) = field {
                response.insert("ImageSignature".into(), field);
            }
            let mut stream = MockStream::with_response(Value::Dictionary(response.clone()));
            assert_eq!(
                ImageMounterClient::new(&mut stream)
                    .lookup_image_signatures_checked("Personalized")
                    .await
                    .unwrap(),
                expected
            );
            let request: plist::Dictionary = plist::from_bytes(&stream.written[4..]).unwrap();
            assert_eq!(request.len(), 2);
            assert_eq!(request["Command"].as_string(), Some("LookupImage"));
            assert_eq!(request["ImageType"].as_string(), Some("Personalized"));
            let mut legacy = MockStream::with_response(Value::Dictionary(response));
            assert_eq!(
                ImageMounterClient::new(&mut legacy)
                    .lookup_image_signatures("Personalized")
                    .await
                    .unwrap(),
                expected.unwrap_or_default()
            );
        }
    }

    #[tokio::test]
    async fn checked_image_metadata_keeps_typed_device_errors_and_rejects_invalid_arrays() {
        for developer_mode in [false, true] {
            let mut stream =
                MockStream::with_response(Value::Dictionary(plist::Dictionary::from_iter([(
                    "Error",
                    Value::String("owned-private-device-error".into()),
                )])));
            let mut client = ImageMounterClient::new(&mut stream);
            let error = if developer_mode {
                client
                    .query_developer_mode_status_checked()
                    .await
                    .unwrap_err()
            } else {
                client
                    .lookup_image_signatures_checked("Developer")
                    .await
                    .unwrap_err()
            };
            assert!(
                matches!(error, ImageMounterError::DeviceError(ref code) if code == "owned-private-device-error")
            );
            assert_eq!(
                crate::classify_error(&error),
                crate::ErrorClass::ServiceFailure
            );
        }
        for field in [
            Value::Boolean(false),
            Value::Array(vec![Value::String("private".into())]),
        ] {
            let mut stream = MockStream::with_response(Value::Dictionary(
                plist::Dictionary::from_iter([("ImageSignature", field)]),
            ));
            let error = ImageMounterClient::new(&mut stream)
                .lookup_image_signatures_checked("Developer")
                .await
                .unwrap_err();
            assert_eq!(crate::classify_error(&error), crate::ErrorClass::Protocol);
        }
    }

    #[tokio::test]
    async fn checked_image_error_field_is_strict_while_legacy_keeps_unknown_device_error() {
        for developer_mode in [false, true] {
            for field in [Value::Boolean(false), Value::Array(vec![])] {
                let response = Value::Dictionary(plist::Dictionary::from_iter([
                    ("Error", field),
                    ("DeveloperModeStatus", Value::Boolean(true)),
                    ("ImageSignature", Value::Array(vec![Value::Data(vec![1])])),
                ]));
                let mut checked = MockStream::with_response(response.clone());
                let mut client = ImageMounterClient::new(&mut checked);
                let error = if developer_mode {
                    client
                        .query_developer_mode_status_checked()
                        .await
                        .unwrap_err()
                } else {
                    client
                        .lookup_image_signatures_checked("Developer")
                        .await
                        .unwrap_err()
                };
                assert_eq!(crate::classify_error(&error), crate::ErrorClass::Protocol);
                let mut legacy = MockStream::with_response(response);
                let mut client = ImageMounterClient::new(&mut legacy);
                let error = if developer_mode {
                    client.query_developer_mode_status().await.unwrap_err()
                } else {
                    client
                        .lookup_image_signatures("Developer")
                        .await
                        .unwrap_err()
                };
                assert!(
                    matches!(error, ImageMounterError::DeviceError(ref code) if code == "unknown error")
                );
            }
        }
    }

    #[tokio::test]
    async fn is_image_mounted_checks_both_image_types() {
        let mut stream = MockStream::with_responses(vec![
            Value::Dictionary(plist::Dictionary::new()),
            Value::Dictionary(plist::Dictionary::from_iter([(
                "ImageSignature".to_string(),
                Value::Array(vec![Value::Data(vec![1, 2, 3])]),
            )])),
        ]);
        let mut client = ImageMounterClient::new(&mut stream);

        let mounted = client.is_image_mounted().await.unwrap();
        assert!(mounted);
    }

    #[tokio::test]
    async fn is_image_mounted_falls_back_to_copy_devices_when_lookup_is_empty() {
        let cases = [
            plist::Dictionary::from_iter([(
                "DiskImageType".to_string(),
                Value::String("Personalized".into()),
            )]),
            plist::Dictionary::from_iter([(
                "MountedPath".to_string(),
                Value::String("/System/Developer".into()),
            )]),
            plist::Dictionary::from_iter([(
                "MountPath".to_string(),
                Value::String("/System/Developer".into()),
            )]),
            plist::Dictionary::from_iter([("ImageSignature".to_string(), Value::Data(vec![0xaa]))]),
            plist::Dictionary::from_iter([(
                "PersonalizedImageType".to_string(),
                Value::String("DeveloperDiskImage".into()),
            )]),
        ];
        for entry in cases {
            let mut stream = MockStream::with_responses(vec![
                Value::Dictionary(plist::Dictionary::new()),
                Value::Dictionary(plist::Dictionary::new()),
                Value::Dictionary(plist::Dictionary::from_iter([(
                    "EntryList".to_string(),
                    Value::Array(vec![Value::Dictionary(entry)]),
                )])),
            ]);
            let mut client = ImageMounterClient::new(&mut stream);
            assert!(client.is_image_mounted().await.unwrap());
        }

        let mut unmounted = MockStream::with_responses(vec![
            Value::Dictionary(plist::Dictionary::new()),
            Value::Dictionary(plist::Dictionary::new()),
            Value::Dictionary(plist::Dictionary::from_iter([(
                "EntryList".to_string(),
                Value::Array(vec![Value::Dictionary(plist::Dictionary::from_iter([
                    (
                        "DiskImageType".to_string(),
                        Value::String("Personalized".into()),
                    ),
                    ("IsMounted".to_string(), Value::Boolean(false)),
                    ("ImageSignature".to_string(), Value::Data(vec![0xaa])),
                ]))]),
            )])),
        ]);
        assert!(!ImageMounterClient::new(&mut unmounted)
            .is_image_mounted()
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn is_image_mounted_tolerates_unsupported_copy_devices() {
        for err in ["UnknownCommand", "InvalidCommand", "Command not supported"] {
            let mut stream = MockStream::with_responses(vec![
                Value::Dictionary(plist::Dictionary::new()),
                Value::Dictionary(plist::Dictionary::new()),
                Value::Dictionary(plist::Dictionary::from_iter([(
                    "Error".to_string(),
                    Value::String(err.into()),
                )])),
            ]);
            assert!(!ImageMounterClient::new(&mut stream)
                .is_image_mounted()
                .await
                .unwrap());
        }
    }

    #[tokio::test]
    async fn is_image_type_mounted_checks_type_and_propagates_other_errors() {
        let mut cryptex = MockStream::with_responses(vec![
            Value::Dictionary(plist::Dictionary::new()),
            Value::Dictionary(plist::Dictionary::from_iter([(
                "EntryList".to_string(),
                Value::Array(vec![Value::Dictionary(plist::Dictionary::from_iter([
                    (
                        "DiskImageType".to_string(),
                        Value::String("Developer".into()),
                    ),
                    ("ImageSignature".to_string(), Value::Data(vec![1, 2])),
                ]))]),
            )])),
        ]);
        assert!(!ImageMounterClient::new(&mut cryptex)
            .is_image_type_mounted("Personalized")
            .await
            .unwrap());

        let mut system_dev = MockStream::with_responses(vec![
            Value::Dictionary(plist::Dictionary::new()),
            Value::Dictionary(plist::Dictionary::from_iter([(
                "EntryList".to_string(),
                Value::Array(vec![Value::Dictionary(plist::Dictionary::from_iter([(
                    "MountPath".to_string(),
                    Value::String("/System/Developer".into()),
                )]))]),
            )])),
        ]);
        assert!(ImageMounterClient::new(&mut system_dev)
            .is_image_type_mounted("Cryptex")
            .await
            .unwrap());

        let mut failed = MockStream::with_responses(vec![
            Value::Dictionary(plist::Dictionary::new()),
            Value::Dictionary(plist::Dictionary::from_iter([(
                "Error".to_string(),
                Value::String("InternalError".into()),
            )])),
        ]);
        let err = ImageMounterClient::new(&mut failed)
            .is_image_type_mounted("Personalized")
            .await
            .unwrap_err();
        assert!(matches!(err, ImageMounterError::DeviceError(ref msg) if msg == "InternalError"));
    }

    #[tokio::test]
    async fn unmount_image_sends_mount_path() {
        let response = Value::Dictionary(plist::Dictionary::new());
        let mut stream = MockStream::with_response(response);
        let mut client = ImageMounterClient::new(&mut stream);

        client.unmount_image("/System/Developer").await.unwrap();

        let len = u32::from_be_bytes(stream.written[..4].try_into().unwrap()) as usize;
        let payload = &stream.written[4..4 + len];
        let dict: plist::Dictionary = plist::from_bytes(payload).unwrap();
        assert_eq!(
            dict.get("Command").and_then(|v| v.as_string()),
            Some("UnmountImage")
        );
        assert_eq!(
            dict.get("MountPath").and_then(|v| v.as_string()),
            Some("/System/Developer")
        );
    }

    #[tokio::test]
    async fn query_nonce_uses_query_nonce_command_and_personalization_nonce() {
        let response = Value::Dictionary(plist::Dictionary::from_iter([(
            "PersonalizationNonce".to_string(),
            Value::Data(vec![0xde, 0xad, 0xbe, 0xef]),
        )]));
        let mut stream = MockStream::with_response(response);
        let mut client = ImageMounterClient::new(&mut stream);

        let nonce = client.query_nonce().await.unwrap();
        assert_eq!(nonce, vec![0xde, 0xad, 0xbe, 0xef]);

        let len = u32::from_be_bytes(stream.written[..4].try_into().unwrap()) as usize;
        let payload = &stream.written[4..4 + len];
        let dict: plist::Dictionary = plist::from_bytes(payload).unwrap();
        assert_eq!(
            dict.get("Command").and_then(|v| v.as_string()),
            Some("QueryNonce")
        );
        assert_eq!(
            dict.get("PersonalizedImageType")
                .and_then(|v| v.as_string()),
            Some("DeveloperDiskImage")
        );
    }

    #[tokio::test]
    async fn copy_devices_roundtrips_entry_list() {
        let response = Value::Dictionary(plist::Dictionary::from_iter([(
            "EntryList".to_string(),
            Value::Array(vec![Value::Dictionary(plist::Dictionary::from_iter([
                (
                    "ImageType".to_string(),
                    Value::String("Personalized".into()),
                ),
                ("ImageSignature".to_string(), Value::Data(vec![0xaa, 0xbb])),
            ]))]),
        )]));
        let mut stream = MockStream::with_response(response);
        let mut client = ImageMounterClient::new(&mut stream);

        let entries = client.copy_devices().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].get("ImageType").and_then(|v| v.as_string()),
            Some("Personalized")
        );
        assert_eq!(
            entries[0].get("ImageSignature").and_then(|v| v.as_data()),
            Some([0xaa, 0xbb].as_slice())
        );

        let len = u32::from_be_bytes(stream.written[..4].try_into().unwrap()) as usize;
        let payload = &stream.written[4..4 + len];
        let dict: plist::Dictionary = plist::from_bytes(payload).unwrap();
        assert_eq!(
            dict.get("Command").and_then(|v| v.as_string()),
            Some("CopyDevices")
        );
    }

    #[tokio::test]
    async fn query_personalization_manifest_roundtrips_request_and_manifest_bytes() {
        let response = Value::Dictionary(plist::Dictionary::from_iter([(
            "ImageSignature".to_string(),
            Value::Data(vec![0xfa, 0xce]),
        )]));
        let mut stream = MockStream::with_response(response);
        let mut client = ImageMounterClient::new(&mut stream);

        let manifest = client
            .query_personalization_manifest("DeveloperDiskImage", &[0xaa, 0xbb])
            .await
            .unwrap();
        assert_eq!(manifest, vec![0xfa, 0xce]);

        let len = u32::from_be_bytes(stream.written[..4].try_into().unwrap()) as usize;
        let payload = &stream.written[4..4 + len];
        let dict: plist::Dictionary = plist::from_bytes(payload).unwrap();
        assert_eq!(
            dict.get("Command").and_then(|v| v.as_string()),
            Some("QueryPersonalizationManifest")
        );
        assert_eq!(
            dict.get("PersonalizedImageType")
                .and_then(|v| v.as_string()),
            Some("DeveloperDiskImage")
        );
        assert_eq!(
            dict.get("ImageType").and_then(|v| v.as_string()),
            Some("DeveloperDiskImage")
        );
        assert_eq!(
            dict.get("ImageSignature").and_then(|v| v.as_data()),
            Some([0xaa, 0xbb].as_slice())
        );
    }

    #[tokio::test]
    async fn query_nonce_with_custom_image_type_uses_provided_personalized_image_type() {
        let response = Value::Dictionary(plist::Dictionary::from_iter([(
            "PersonalizationNonce".to_string(),
            Value::Data(vec![0xde, 0xad]),
        )]));
        let mut stream = MockStream::with_response(response);
        let mut client = ImageMounterClient::new(&mut stream);

        let nonce = client.query_nonce_with_type("Cryptex").await.unwrap();
        assert_eq!(nonce, vec![0xde, 0xad]);

        let len = u32::from_be_bytes(stream.written[..4].try_into().unwrap()) as usize;
        let payload = &stream.written[4..4 + len];
        let dict: plist::Dictionary = plist::from_bytes(payload).unwrap();
        assert_eq!(
            dict.get("Command").and_then(|v| v.as_string()),
            Some("QueryNonce")
        );
        assert_eq!(
            dict.get("PersonalizedImageType")
                .and_then(|v| v.as_string()),
            Some("Cryptex")
        );
    }

    #[tokio::test]
    async fn query_personalization_identifiers_with_custom_type_uses_provided_image_type() {
        let response = Value::Dictionary(plist::Dictionary::from_iter([(
            "PersonalizationIdentifiers".to_string(),
            Value::Dictionary(plist::Dictionary::from_iter([(
                "BoardId".to_string(),
                Value::Integer(12.into()),
            )])),
        )]));
        let mut stream = MockStream::with_response(response);
        let mut client = ImageMounterClient::new(&mut stream);

        let identifiers = client
            .query_personalization_identifiers_with_type("Cryptex")
            .await
            .unwrap();
        assert_eq!(
            identifiers
                .get("BoardId")
                .and_then(|v| v.as_unsigned_integer()),
            Some(12)
        );

        let len = u32::from_be_bytes(stream.written[..4].try_into().unwrap()) as usize;
        let payload = &stream.written[4..4 + len];
        let dict: plist::Dictionary = plist::from_bytes(payload).unwrap();
        assert_eq!(
            dict.get("Command").and_then(|v| v.as_string()),
            Some("QueryPersonalizationIdentifiers")
        );
        assert_eq!(
            dict.get("PersonalizedImageType")
                .and_then(|v| v.as_string()),
            Some("Cryptex")
        );
    }
    #[tokio::test]
    async fn personalized_mount_sends_ticket_and_trustcache_at_correct_stages() {
        let (client_stream, mut device_stream) = tokio::io::duplex(8192);
        let device = tokio::spawn(async move {
            let ids = recv_plist(&mut device_stream).await.unwrap();
            assert_eq!(
                ids,
                plist::Dictionary::from_iter([
                    (
                        "Command",
                        Value::String("QueryPersonalizationIdentifiers".into())
                    ),
                    (
                        "PersonalizedImageType",
                        Value::String("DeveloperDiskImage".into())
                    ),
                ])
            );
            send_plist(
                &mut device_stream,
                &Value::Dictionary(plist::Dictionary::from_iter([(
                    "PersonalizationIdentifiers",
                    Value::Dictionary(plist::Dictionary::new()),
                )])),
            )
            .await
            .unwrap();
            let nonce = recv_plist(&mut device_stream).await.unwrap();
            assert_eq!(
                nonce,
                plist::Dictionary::from_iter([
                    ("Command", Value::String("QueryNonce".into())),
                    (
                        "PersonalizedImageType",
                        Value::String("DeveloperDiskImage".into())
                    ),
                ])
            );
            send_plist(
                &mut device_stream,
                &Value::Dictionary(plist::Dictionary::from_iter([(
                    "PersonalizationNonce",
                    Value::Data(vec![9]),
                )])),
            )
            .await
            .unwrap();
            let upload = recv_plist(&mut device_stream).await.unwrap();
            assert_eq!(
                upload,
                plist::Dictionary::from_iter([
                    ("Command", Value::String("ReceiveBytes".into())),
                    ("ImageType", Value::String("Personalized".into())),
                    ("ImageSize", Value::Integer(3u64.into())),
                    ("ImageSignature", Value::Data(vec![7, 8])),
                ])
            );
            send_plist(
                &mut device_stream,
                &Value::Dictionary(plist::Dictionary::from_iter([(
                    "Status",
                    Value::String("ReceiveBytesAck".into()),
                )])),
            )
            .await
            .unwrap();
            let mut image = [0; 3];
            device_stream.read_exact(&mut image).await.unwrap();
            assert_eq!(image, [1, 2, 3]);
            send_plist(
                &mut device_stream,
                &Value::Dictionary(plist::Dictionary::from_iter([(
                    "Status",
                    Value::String("Complete".into()),
                )])),
            )
            .await
            .unwrap();
            let mount = recv_plist(&mut device_stream).await.unwrap();
            assert_eq!(
                mount,
                plist::Dictionary::from_iter([
                    ("Command", Value::String("MountImage".into())),
                    ("ImageType", Value::String("Personalized".into())),
                    ("ImageSignature", Value::Data(vec![7, 8])),
                    ("ImageTrustCache", Value::Data(vec![5, 6])),
                ])
            );
            send_plist(
                &mut device_stream,
                &Value::Dictionary(plist::Dictionary::from_iter([(
                    "Status",
                    Value::String("Complete".into()),
                )])),
            )
            .await
            .unwrap();
        });
        ImageMounterClient::new(client_stream)
            .mount_personalized(&[5, 6], b"manifest", &[1, 2, 3], &[7, 8])
            .await
            .unwrap();
        device.await.unwrap();
    }
}
