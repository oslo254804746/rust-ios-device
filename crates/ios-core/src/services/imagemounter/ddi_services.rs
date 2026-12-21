//! DeveloperDiskImage (DDI) RSD service registry and missing-service hints.
//!
//! Reference: `pymobiledevice3/remote/ddi_services.py`.

use crate::error::CoreError;

/// Known DeveloperDiskImage build identifiers, oldest first.
pub const DDI_BUILDS: &[&str] = &[
    "15A5160n", "15A240d", "15F31c", "16A242d", "16B40", "16E5121h", "17A324", "17B5045g",
    "17E5179g", "27A5194q", "27A5228h", "27B52", "27C47",
];

/// Metadata for an RSD service exposed by a mounted DeveloperDiskImage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DdiServiceEntry {
    pub name: &'static str,
    pub first_build: &'static str,
    pub last_build: Option<&'static str>,
}

const HINT_DDI_BASE: &str =
    "this RSD service is provided by the DeveloperDiskImage; mount a DDI with `ios ddi mount`";
const HINT_DDI_16E5121H: &str =
    "this RSD service requires a DeveloperDiskImage from build 16E5121h or later (`ios ddi mount`)";
const HINT_DDI_17E5179G: &str =
    "this RSD service requires a DeveloperDiskImage from build 17E5179g or later (`ios ddi mount`)";
const HINT_DDI_27A5194Q: &str =
    "this RSD service requires an iOS 27+/Xcode 27+ DeveloperDiskImage (build 27A5194q or later); mount or replace the Cryptex DDI with `ios ddi mount`";

/// RSD services declared by launch daemons inside the DeveloperDiskImage.
pub const DDI_SERVICES: &[DdiServiceEntry] = &[
    DdiServiceEntry {
        name: "com.apple.coredevice.appservice",
        first_build: "15A5160n",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.coredevice.configuration",
        first_build: "27A5194q",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.coredevice.debugserverproxy",
        first_build: "16E5121h",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.coredevice.devicecontrol",
        first_build: "27A5194q",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.coredevice.deviceinfo",
        first_build: "15A5160n",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.coredevice.diagnosticsservice",
        first_build: "15A5160n",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.coredevice.displayservice",
        first_build: "27A5194q",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.coredevice.fileservice.control",
        first_build: "15A5160n",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.coredevice.fileservice.data",
        first_build: "15A5160n",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.coredevice.hid.indigo",
        first_build: "27A5194q",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.coredevice.hid.universalhid",
        first_build: "27A5194q",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.coredevice.hid.universalhidservice",
        first_build: "27A5194q",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.coredevice.iconservice",
        first_build: "17E5179g",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.coredevice.locationservice",
        first_build: "27A5194q",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.coredevice.openstdiosocket",
        first_build: "15A5160n",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.coredevice.pasteboardservice",
        first_build: "27A5194q",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.coredevice.screencaptureservice",
        first_build: "27A5194q",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.dt.testmanagerd.remote",
        first_build: "15A5160n",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.dt.testmanagerd.remote.automation",
        first_build: "15A5160n",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.gputools.remote.agent",
        first_build: "15A5160n",
        last_build: None,
    },
    DdiServiceEntry {
        name: "com.apple.internal.dt.remote.debugproxy",
        first_build: "15A5160n",
        last_build: None,
    },
];

/// Look up the static DDI service descriptor for `name`, if known.
pub fn find_ddi_service(name: &str) -> Option<&'static DdiServiceEntry> {
    DDI_SERVICES.iter().find(|entry| entry.name == name)
}

/// Whether `name` is an RSD service provided by a mounted DeveloperDiskImage.
pub fn is_ddi_service(name: &str) -> bool {
    find_ddi_service(name).is_some()
}

/// Return a static mount/upgrade hint if `name` is a DeveloperDiskImage service.
pub fn ddi_service_hint(name: &str) -> Option<&'static str> {
    let entry = find_ddi_service(name)?;
    Some(match entry.first_build {
        "27A5194q" => HINT_DDI_27A5194Q,
        "17E5179g" => HINT_DDI_17E5179G,
        "16E5121h" => HINT_DDI_16E5121H,
        _ => HINT_DDI_BASE,
    })
}

/// Whether `err` is `XpcError::ServiceNotFound` for a known DeveloperDiskImage service.
pub fn is_missing_ddi_service_error(err: &CoreError) -> bool {
    matches!(
        err,
        CoreError::Xpc(crate::XpcError::ServiceNotFound(name)) if is_ddi_service(name)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ddi_builds_include_latest_personalized_and_cryptex_builds() {
        assert!(DDI_BUILDS.contains(&super::super::download::LATEST_PERSONALIZED_DDI_BUILD_ID));
        #[cfg(feature = "cryptex")]
        assert_eq!(
            DDI_BUILDS.last().copied(),
            Some(crate::services::cryptex::LATEST_CRYPTEX_DDI_BUILD_ID)
        );
        assert_eq!(DDI_BUILDS.last().copied(), Some("27C47"));
    }

    #[test]
    fn lookup_and_hints_cover_known_and_unknown_services() {
        assert!(is_ddi_service("com.apple.coredevice.appservice"));
        assert!(is_ddi_service("com.apple.coredevice.screencaptureservice"));
        assert!(is_ddi_service("com.apple.coredevice.iconservice"));
        assert!(is_ddi_service("com.apple.dt.testmanagerd.remote"));
        assert!(!is_ddi_service("com.apple.security.cryptexd.remote"));
        assert!(!is_ddi_service("synthetic.private.missing"));

        for entry in DDI_SERVICES {
            assert!(DDI_BUILDS.contains(&entry.first_build));
            if let Some(last) = entry.last_build {
                assert!(DDI_BUILDS.contains(&last));
            }
            assert!(ddi_service_hint(entry.name).is_some());
        }

        let capture_hint = ddi_service_hint("com.apple.coredevice.screencaptureservice").unwrap();
        assert!(capture_hint.contains("27A5194q"));

        let icon_hint = ddi_service_hint("com.apple.coredevice.iconservice").unwrap();
        assert!(icon_hint.contains("17E5179g"));

        let debug_hint = ddi_service_hint("com.apple.coredevice.debugserverproxy").unwrap();
        assert!(debug_hint.contains("16E5121h"));

        assert!(ddi_service_hint("com.apple.security.cryptexd.remote").is_none());
    }

    #[test]
    fn identifies_missing_ddi_service_errors_without_rewriting_error_type() {
        let missing_ddi = CoreError::Xpc(crate::XpcError::ServiceNotFound(
            "com.apple.coredevice.screencaptureservice".into(),
        ));
        assert!(is_missing_ddi_service_error(&missing_ddi));

        let missing_other = CoreError::Xpc(crate::XpcError::ServiceNotFound(
            "com.apple.security.cryptexd.remote".into(),
        ));
        assert!(!is_missing_ddi_service_error(&missing_other));

        let io_err = CoreError::Io(std::io::Error::from(std::io::ErrorKind::TimedOut));
        assert!(!is_missing_ddi_service_error(&io_err));
    }
}
