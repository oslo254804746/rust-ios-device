//! Manifest-directed Cryptex DDI assets. Large images remain on disk.

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use indexmap::IndexMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{CryptexError, Result};
use crate::xpc::message::XpcValue;

pub const LATEST_CRYPTEX_DDI_BUILD_ID: &str = "27C47";
const REPOSITORY_BASE: &str = "https://raw.githubusercontent.com/doronz88/DeveloperDiskImage";
const CRYPTEX_IMAGE_ROOT: &str = "PersonalizedImages/Xcode_iOS_DDI_Cryptex";
pub(super) const MAX_METADATA_BYTES: u64 = 16 * 1024 * 1024;
pub(super) const MAX_IMAGE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const PAYLOADS: [(&str, &str); 4] = [
    ("Cryptex1,GenericDmg", "Image.dmg"),
    ("Cryptex1,GenericTrustCache", "Image.dmg.trustcache"),
    ("Cryptex1,CryptexInfoPlist", "Image.dmg.cryptex_info"),
    ("Cryptex1,GenericVolume", "Image.dmg.root_hash"),
];

/// A validated unpacked DDI Restore directory. Payloads are streamed on install.
pub struct CryptexDdiAssets {
    pub build_identity: plist::Dictionary,
    pub build_id: String,
    pub(super) paths: [PathBuf; 4],
}

impl CryptexDdiAssets {
    /// Load either Xcode's Restore directory or a downloaded normalized bundle.
    pub async fn load(restore_dir: &Path) -> Result<Self> {
        let root = tokio::fs::canonicalize(restore_dir).await?;
        let manifest_path = safe_payload_path(&root, "BuildManifest.plist").await?;
        let data = read_metadata(&manifest_path).await?;
        let (build_id, identity) = parse_identity(&data)?;
        let mut paths = Vec::with_capacity(4);
        for (index, (key, _)) in PAYLOADS.iter().enumerate() {
            let path = safe_payload_path(&root, payload_name(&identity, key)?).await?;
            validate_file(
                &path,
                if index == 0 {
                    MAX_IMAGE_BYTES
                } else {
                    MAX_METADATA_BYTES
                },
            )
            .await?;
            paths.push(path);
        }
        let assets = Self {
            build_identity: identity,
            build_id,
            paths: paths
                .try_into()
                .map_err(|_| CryptexError::Protocol("invalid asset count".into()))?,
        };
        // Validate the install arguments before contacting a device or TSS.
        assets.properties()?;
        Ok(assets)
    }

    /// Download and atomically cache the published Cryptex bundle.
    pub async fn download(cache_dir: Option<&Path>) -> Result<Self> {
        let base = cache_dir.map(Path::to_path_buf).unwrap_or_else(|| {
            dirs_next::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".ios-rs/ddi")
        });
        let destination = base.join(format!("cryptex-{LATEST_CRYPTEX_DDI_BUILD_ID}"));
        if let Ok(assets) = Self::load(&destination).await {
            if assets.build_id == LATEST_CRYPTEX_DDI_BUILD_ID {
                return Ok(assets);
            }
        }
        tokio::fs::create_dir_all(&base).await?;
        let stage = base.join(format!(".cryptex-download-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir(&stage).await?;
        let _cleanup = DownloadStage(stage.clone());
        let result = download_into(&stage).await;
        if let Err(error) = result {
            let _ = tokio::fs::remove_dir_all(&stage).await;
            return Err(error);
        }
        publish_stage(&stage, &destination).await
    }

    pub fn nonce_domain_handle(&self) -> Result<u64> {
        integer(&self.build_identity, "Cryptex1,NonceDomain")
    }

    pub(super) fn properties(&self) -> Result<XpcValue> {
        let identity = &self.build_identity;
        let mut properties = IndexMap::new();
        properties.insert("MountedCryptex".to_string(), XpcValue::Bool(false));
        properties.insert(
            "Cryptex1,UseProductClass".to_string(),
            XpcValue::Bool(boolean(identity, "Cryptex1,UseProductClass")?),
        );
        for key in ["Cryptex1,SubType", "Cryptex1,NonceDomain"] {
            properties.insert(key.into(), XpcValue::Uint64(integer(identity, key)?));
        }
        properties.insert(
            "Cryptex1,Version".to_string(),
            XpcValue::String(string(identity, "Cryptex1,Version")?.into()),
        );
        properties.insert(
            "Cryptex1,PreauthVersion".to_string(),
            XpcValue::String(string(identity, "Cryptex1,PreauthorizationVersion")?.into()),
        );
        Ok(XpcValue::Dictionary(properties))
    }
}

pub(super) async fn publish_stage(stage: &Path, destination: &Path) -> Result<CryptexDdiAssets> {
    // Never replace a possibly in-use cache. Incomplete existing directories
    // are reported explicitly so a concurrent installation cannot lose files.
    if let Err(error) = tokio::fs::rename(stage, destination).await {
        let _ = tokio::fs::remove_dir_all(stage).await;
        if let Ok(assets) = CryptexDdiAssets::load(destination).await {
            if assets.build_id == LATEST_CRYPTEX_DDI_BUILD_ID {
                return Ok(assets);
            }
        }
        return Err(super::native_error(
            error.kind(),
            "publish Cryptex cache",
            error,
        ));
    }
    CryptexDdiAssets::load(destination).await
}

// A cancelled download must not retain a partial multi-gigabyte image. This
// private directory contains only our five files, so cleanup remains small.
struct DownloadStage(PathBuf);

impl Drop for DownloadStage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn download_into(stage: &Path) -> Result<()> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(600));
    if let Some(proxy_url) = resolve_system_download_proxy("raw.githubusercontent.com") {
        match reqwest::Proxy::all(&proxy_url) {
            Ok(proxy) => {
                builder = builder.proxy(proxy);
            }
            Err(error) => {
                tracing::warn!(
                    error = %crate::redaction::diagnostic_error(&error),
                    "ignoring invalid Windows system proxy for Cryptex DDI download"
                );
            }
        }
    }
    let client = build_download_client(builder)?;
    fetch(
        &client,
        "BuildManifest.plist",
        &stage.join("BuildManifest.plist"),
        MAX_METADATA_BYTES,
    )
    .await?;
    let (build, identity) =
        parse_identity(&read_metadata(&stage.join("BuildManifest.plist")).await?)?;
    if build != LATEST_CRYPTEX_DDI_BUILD_ID {
        return Err(CryptexError::Download(format!("published Cryptex build {build} differs from expected {LATEST_CRYPTEX_DDI_BUILD_ID}; use ddi mount --path with a matching Restore directory")));
    }
    for (index, (key, published)) in PAYLOADS.iter().enumerate() {
        let name = payload_name(&identity, key)?;
        validate_relative_path(name)?;
        let path = stage.join(name);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        fetch(
            &client,
            published,
            &path,
            if index == 0 {
                MAX_IMAGE_BYTES
            } else {
                MAX_METADATA_BYTES
            },
        )
        .await?;
    }
    CryptexDdiAssets::load(stage).await?;
    Ok(())
}

pub(super) fn repository_url() -> String {
    format!("{REPOSITORY_BASE}/ddi-{LATEST_CRYPTEX_DDI_BUILD_ID}/{CRYPTEX_IMAGE_ROOT}")
}

async fn fetch(client: &reqwest::Client, name: &str, destination: &Path, limit: u64) -> Result<()> {
    fetch_at(
        client,
        &format!("{}/{name}", repository_url()),
        name,
        destination,
        limit,
    )
    .await
}

pub(super) fn build_download_client(builder: reqwest::ClientBuilder) -> Result<reqwest::Client> {
    builder
        .build()
        .map_err(|source| download_error("build Cryptex download client", source))
}

#[cfg(windows)]
fn has_env_proxy() -> bool {
    [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ]
    .iter()
    .any(|name| std::env::var(name).is_ok_and(|value| !value.trim().is_empty()))
}

#[cfg(windows)]
fn resolve_system_download_proxy(host: &str) -> Option<String> {
    if has_env_proxy() {
        return None;
    }
    win_proxy::read_wininet_proxy_for_host(host)
}

#[cfg(not(windows))]
fn resolve_system_download_proxy(_host: &str) -> Option<String> {
    None
}

#[cfg(any(windows, test))]
fn parse_windows_proxy_server(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let mut https_entry = None;
    let mut http_entry = None;
    let mut default_entry = None;

    for part in raw
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        if let Some((scheme, value)) = part.split_once('=') {
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            if scheme.trim().eq_ignore_ascii_case("https") && https_entry.is_none() {
                https_entry = Some(value);
            } else if scheme.trim().eq_ignore_ascii_case("http") && http_entry.is_none() {
                http_entry = Some(value);
            }
        } else if default_entry.is_none() {
            default_entry = Some(part);
        }
    }

    let selected = https_entry.or(http_entry).or(default_entry)?;
    normalize_http_proxy_url(selected)
}

#[cfg(any(windows, test))]
fn normalize_http_proxy_url(entry: &str) -> Option<String> {
    let entry = entry.trim();
    if entry.is_empty() {
        return None;
    }
    if let Some((scheme, _)) = entry.split_once("://") {
        if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
            return Some(entry.to_string());
        }
        return None;
    }
    Some(format!("http://{entry}"))
}

#[cfg(any(windows, test))]
fn windows_proxy_bypasses_host(overrides: &str, host: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    for rule in overrides
        .split([';', ','])
        .map(str::trim)
        .filter(|rule| !rule.is_empty())
    {
        if rule == "*" {
            return true;
        }
        if rule.eq_ignore_ascii_case("<local>") {
            if !host.contains('.') {
                return true;
            }
            continue;
        }
        let rule = rule.to_ascii_lowercase();
        let rule = rule
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(&rule);
        let rule = rule.split(':').next().unwrap_or(rule);
        if rule == host {
            return true;
        }
        if rule
            .strip_prefix("*.")
            .or_else(|| rule.strip_prefix('.'))
            .is_some_and(|suffix| host == suffix || host.ends_with(&format!(".{suffix}")))
        {
            return true;
        }
        if rule
            .strip_suffix('*')
            .is_some_and(|prefix| !prefix.is_empty() && host.starts_with(prefix))
        {
            return true;
        }
    }
    false
}

#[cfg(windows)]
mod win_proxy {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    type Hkey = *mut std::ffi::c_void;
    const HKEY_CURRENT_USER: Hkey = -2_147_483_647_i32 as isize as Hkey;
    const KEY_READ: u32 = 0x0002_0019;
    const ERROR_SUCCESS: u32 = 0;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const REG_DWORD: u32 = 4;
    const MAX_REG_VALUE_BYTES: u32 = 16 * 1024;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(
            hkey: Hkey,
            sub_key: *const u16,
            options: u32,
            sam_desired: u32,
            result: *mut Hkey,
        ) -> u32;
        fn RegQueryValueExW(
            hkey: Hkey,
            value_name: *const u16,
            reserved: *const u32,
            value_type: *mut u32,
            data: *mut u8,
            data_len: *mut u32,
        ) -> u32;
        fn RegCloseKey(hkey: Hkey) -> u32;
    }

    pub(super) struct RegKey(Hkey);

    impl Drop for RegKey {
        fn drop(&mut self) {
            // SAFETY: `self.0` was opened by `RegOpenKeyExW` and is closed once.
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    fn wide_nul(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub(super) fn open_internet_settings() -> Option<RegKey> {
        let sub_key = wide_nul(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
        let mut handle: Hkey = std::ptr::null_mut();
        // SAFETY: `sub_key` is NUL-terminated UTF-16 and `handle` is valid out-storage.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                sub_key.as_ptr(),
                0,
                KEY_READ,
                &mut handle,
            )
        };
        if status == ERROR_SUCCESS && !handle.is_null() {
            Some(RegKey(handle))
        } else {
            None
        }
    }

    fn query_dword(key: &RegKey, name: &str) -> Option<u32> {
        let name = wide_nul(name);
        let mut kind = 0u32;
        let mut value = 0u32;
        let mut len = std::mem::size_of::<u32>() as u32;
        // SAFETY: `key.0` is an open HKEY, `name` is NUL-terminated, and `value` has `len` bytes.
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                std::ptr::null(),
                &mut kind,
                (&mut value as *mut u32).cast::<u8>(),
                &mut len,
            )
        };
        (status == ERROR_SUCCESS && kind == REG_DWORD && len == 4).then_some(value)
    }

    fn query_string(key: &RegKey, name: &str) -> Option<String> {
        let name = wide_nul(name);
        let mut kind = 0u32;
        let mut len = 0u32;
        // SAFETY: Querying required byte length with a null data buffer.
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                std::ptr::null(),
                &mut kind,
                std::ptr::null_mut(),
                &mut len,
            )
        };
        if status != ERROR_SUCCESS
            || !matches!(kind, REG_SZ | REG_EXPAND_SZ)
            || len == 0
            || len > MAX_REG_VALUE_BYTES
        {
            return None;
        }
        let words = (len as usize).div_ceil(2);
        let mut buf = vec![0u16; words];
        let mut actual_len = (words * 2) as u32;
        // SAFETY: `buf` has `actual_len` writable bytes and `key.0` is an open HKEY.
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                std::ptr::null(),
                &mut kind,
                buf.as_mut_ptr().cast::<u8>(),
                &mut actual_len,
            )
        };
        if status != ERROR_SUCCESS || !matches!(kind, REG_SZ | REG_EXPAND_SZ) {
            return None;
        }
        let valid_words = (actual_len as usize / 2).min(buf.len());
        let trimmed = match buf[..valid_words].iter().position(|&c| c == 0) {
            Some(pos) => &buf[..pos],
            None => &buf[..valid_words],
        };
        OsString::from_wide(trimmed).into_string().ok()
    }

    pub(super) fn read_wininet_proxy_for_host(host: &str) -> Option<String> {
        let key = open_internet_settings()?;
        if query_dword(&key, "ProxyEnable").unwrap_or(0) == 0 {
            return None;
        }
        if query_string(&key, "ProxyOverride")
            .is_some_and(|overrides| super::windows_proxy_bypasses_host(&overrides, host))
        {
            return None;
        }
        let server = query_string(&key, "ProxyServer")?;
        super::parse_windows_proxy_server(&server)
    }
}

fn download_error(phase: &'static str, source: reqwest::Error) -> CryptexError {
    let kind = if source.is_timeout() {
        std::io::ErrorKind::TimedOut
    } else if source.is_builder() {
        std::io::ErrorKind::InvalidInput
    } else {
        std::io::ErrorKind::Other
    };
    super::native_error(kind, phase, source)
}

pub(super) async fn fetch_at(
    client: &reqwest::Client,
    url: &str,
    name: &str,
    destination: &Path,
    limit: u64,
) -> Result<()> {
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|source| download_error("request Cryptex asset", source))?;
    if !response.status().is_success() || response.content_length().is_some_and(|size| size > limit)
    {
        return Err(CryptexError::Download(format!(
            "invalid {name} download status or size ({})",
            response.status()
        )));
    }
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .await?;
    let mut received = 0u64;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|source| download_error("read Cryptex asset", source))?
    {
        received += chunk.len() as u64;
        if received > limit {
            return Err(CryptexError::Download(format!(
                "{name} exceeds download limit"
            )));
        }
        file.write_all(&chunk).await?;
    }
    if received == 0 {
        return Err(CryptexError::Download(format!("{name} is empty")));
    }
    file.flush().await?;
    Ok(())
}

fn parse_identity(data: &[u8]) -> Result<(String, plist::Dictionary)> {
    let value: plist::Value = plist::from_bytes(data)?;
    let root = value
        .as_dictionary()
        .ok_or_else(|| CryptexError::Protocol("BuildManifest is not a dictionary".into()))?;
    let build = string(root, "ProductBuildVersion")?.to_string();
    let identities = root
        .get("BuildIdentities")
        .and_then(plist::Value::as_array)
        .ok_or_else(|| CryptexError::Protocol("missing BuildIdentities".into()))?;
    let candidates: Vec<_> = identities
        .iter()
        .filter_map(plist::Value::as_dictionary)
        .filter(|identity| {
            identity
                .get("Info")
                .and_then(plist::Value::as_dictionary)
                .and_then(|info| info.get("Variant"))
                .and_then(plist::Value::as_string)
                .is_some_and(|variant| variant.ends_with("Developer Disk Image Cryptex"))
        })
        .collect();
    if candidates.len() != 1 {
        return Err(CryptexError::Protocol(
            "manifest must have exactly one Developer Disk Image Cryptex identity".into(),
        ));
    }
    Ok((build, candidates[0].clone()))
}

fn payload_name<'a>(identity: &'a plist::Dictionary, key: &str) -> Result<&'a str> {
    identity
        .get("Manifest")
        .and_then(plist::Value::as_dictionary)
        .and_then(|entries| entries.get(key))
        .and_then(plist::Value::as_dictionary)
        .and_then(|entry| entry.get("Info"))
        .and_then(plist::Value::as_dictionary)
        .and_then(|info| info.get("Path"))
        .and_then(plist::Value::as_string)
        .ok_or_else(|| CryptexError::Protocol(format!("missing {key} payload path")))
}

fn validate_relative_path(name: &str) -> Result<()> {
    if name.is_empty()
        || name.contains(['\\', ':'])
        || Path::new(name)
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(CryptexError::Protocol("unsafe Cryptex payload path".into()));
    }
    Ok(())
}

async fn safe_payload_path(root: &Path, name: &str) -> Result<PathBuf> {
    validate_relative_path(name)?;
    let path = tokio::fs::canonicalize(root.join(name)).await?;
    if !path.starts_with(root) {
        return Err(CryptexError::Protocol(
            "Cryptex payload escapes Restore directory".into(),
        ));
    }
    Ok(path)
}

pub(super) async fn validate_file(path: &Path, limit: u64) -> Result<u64> {
    let meta = tokio::fs::metadata(path).await?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > limit {
        return Err(CryptexError::Protocol(
            "Cryptex payload is empty, oversized, or not a regular file".into(),
        ));
    }
    Ok(meta.len())
}

async fn read_metadata(path: &Path) -> Result<Vec<u8>> {
    validate_file(path, MAX_METADATA_BYTES).await?;
    let mut data = Vec::new();
    tokio::fs::File::open(path)
        .await?
        .take(MAX_METADATA_BYTES + 1)
        .read_to_end(&mut data)
        .await?;
    if data.len() as u64 > MAX_METADATA_BYTES {
        return Err(CryptexError::Protocol(
            "Cryptex metadata grew past size limit".into(),
        ));
    }
    Ok(data)
}

pub(super) fn integer(dictionary: &plist::Dictionary, key: &str) -> Result<u64> {
    let value = match dictionary.get(key) {
        Some(plist::Value::Integer(value)) => value.as_unsigned(),
        Some(plist::Value::String(value)) => value
            .strip_prefix("0x")
            .or_else(|| value.strip_prefix("0X"))
            .map(|value| u64::from_str_radix(value, 16).ok())
            .unwrap_or_else(|| value.parse().ok()),
        _ => None,
    };
    value.ok_or_else(|| CryptexError::Protocol(format!("missing or invalid unsigned {key}")))
}

pub(super) fn string<'a>(dictionary: &'a plist::Dictionary, key: &str) -> Result<&'a str> {
    dictionary
        .get(key)
        .and_then(plist::Value::as_string)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| CryptexError::Protocol(format!("missing or invalid {key}")))
}

pub(super) fn boolean(dictionary: &plist::Dictionary, key: &str) -> Result<bool> {
    dictionary
        .get(key)
        .and_then(plist::Value::as_boolean)
        .ok_or_else(|| CryptexError::Protocol(format!("missing or invalid boolean {key}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_payload_traversal_on_all_hosts() {
        for name in [
            "",
            "../image",
            "/tmp/image",
            "Firmware/../../image",
            "C:\\image",
            "Firmware\\image",
        ] {
            assert!(validate_relative_path(name).is_err(), "{name}");
        }
        assert!(validate_relative_path("Firmware/Image.dmg.trustcache").is_ok());
    }

    #[test]
    fn rejects_missing_or_ambiguous_cryptex_identity() {
        let identity = plist::Value::Dictionary(plist::Dictionary::from_iter([(
            "Info".to_string(),
            plist::Value::Dictionary(plist::Dictionary::from_iter([(
                "Variant".to_string(),
                plist::Value::String("iOS Customer Developer Disk Image Cryptex".into()),
            )])),
        )]));
        for identities in [vec![], vec![identity.clone(), identity.clone()]] {
            let mut data = Vec::new();
            plist::to_writer_xml(
                &mut data,
                &plist::Dictionary::from_iter([
                    ("ProductBuildVersion".to_string(), "fixture".into()),
                    (
                        "BuildIdentities".to_string(),
                        plist::Value::Array(identities),
                    ),
                ]),
            )
            .unwrap();
            assert!(parse_identity(&data).is_err());
        }
    }

    #[tokio::test]
    async fn rejects_oversized_or_nonregular_payloads_before_reading() {
        let root = std::env::temp_dir().join(format!("ios-cryptex-size-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir(&root).await.unwrap();
        let path = root.join("image");
        let file = tokio::fs::File::create(&path).await.unwrap();
        assert!(validate_file(&path, MAX_IMAGE_BYTES).await.is_err());
        file.set_len(MAX_IMAGE_BYTES + 1).await.unwrap();
        assert!(validate_file(&path, MAX_IMAGE_BYTES).await.is_err());
        assert!(validate_file(&root, MAX_IMAGE_BYTES).await.is_err());
        drop(file);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[test]
    fn discarded_download_stage_removes_partial_payloads() {
        let stage =
            std::env::temp_dir().join(format!("ios-cryptex-cancel-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&stage).unwrap();
        std::fs::write(stage.join("Image.dmg"), b"partial").unwrap();
        drop(DownloadStage(stage.clone()));
        assert!(!stage.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_symlinks_escaping_restore_directory() {
        let root = std::env::temp_dir().join(format!("ios-cryptex-link-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(root.join("Restore"))
            .await
            .unwrap();
        tokio::fs::write(root.join("outside"), b"fixture")
            .await
            .unwrap();
        std::os::unix::fs::symlink(root.join("outside"), root.join("Restore/image")).unwrap();
        let restore = tokio::fs::canonicalize(root.join("Restore")).await.unwrap();
        assert!(safe_payload_path(&restore, "image").await.is_err());
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[test]
    fn parses_windows_wininet_proxy_server_formats() {
        assert_eq!(
            parse_windows_proxy_server("127.0.0.1:7897").as_deref(),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            parse_windows_proxy_server("http://127.0.0.1:7897").as_deref(),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            parse_windows_proxy_server("http=127.0.0.1:8080;https=127.0.0.1:8443").as_deref(),
            Some("http://127.0.0.1:8443")
        );
        assert_eq!(
            parse_windows_proxy_server("http=127.0.0.1:8080;socks=127.0.0.1:1080").as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert_eq!(
            parse_windows_proxy_server("https=https://proxy.corp:8443").as_deref(),
            Some("https://proxy.corp:8443")
        );
        assert_eq!(parse_windows_proxy_server("socks=127.0.0.1:1080"), None);
        assert_eq!(parse_windows_proxy_server("socks5://127.0.0.1:1080"), None);
        assert_eq!(parse_windows_proxy_server("   "), None);
    }

    #[test]
    fn matches_windows_wininet_proxy_override_rules() {
        let typical = "localhost;127.*;192.168.*;10.*;*.local;<local>";
        assert!(!windows_proxy_bypasses_host(
            typical,
            "raw.githubusercontent.com"
        ));
        assert!(windows_proxy_bypasses_host(typical, "127.0.0.1"));
        assert!(windows_proxy_bypasses_host(typical, "localhost"));
        assert!(windows_proxy_bypasses_host(typical, "intranet"));
        assert!(windows_proxy_bypasses_host(typical, "box.local"));
        assert!(windows_proxy_bypasses_host(
            "*.githubusercontent.com",
            "raw.githubusercontent.com"
        ));
        assert!(!windows_proxy_bypasses_host(
            "*.githubusercontent.com",
            "notgithubusercontent.com"
        ));
        assert!(windows_proxy_bypasses_host(
            "*",
            "raw.githubusercontent.com"
        ));
    }

    #[cfg(windows)]
    #[test]
    fn reads_windows_wininet_proxy_without_panicking_and_builds_proxy_if_enabled() {
        assert!(
            win_proxy::open_internet_settings().is_some(),
            "HKCU Internet Settings registry key must open on Windows"
        );
        if let Some(proxy_url) = win_proxy::read_wininet_proxy_for_host("raw.githubusercontent.com")
        {
            assert!(
                reqwest::Proxy::all(&proxy_url).is_ok(),
                "resolved WinINET proxy {proxy_url} must be accepted by reqwest"
            );
        }
        assert!(win_proxy::read_wininet_proxy_for_host("127.0.0.1").is_none());
    }
}
