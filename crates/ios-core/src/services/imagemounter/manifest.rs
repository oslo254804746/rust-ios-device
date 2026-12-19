//! BuildManifest.plist parser for personalized DDI mounting.
//!
//! Extracts BuildIdentity entries and matches them against device board/chip IDs.
//!
//! Reference: go-ios/ios/imagemounter/manifest.go

use super::protocol::ImageMounterError;

/// Parsed BuildManifest.plist.
pub struct BuildManifest {
    pub build_identities: Vec<plist::Dictionary>,
}

impl BuildManifest {
    /// Parse a BuildManifest.plist from bytes.
    pub fn parse(data: &[u8]) -> Result<Self, ImageMounterError> {
        let val: plist::Value = plist::from_bytes(data)?;

        let dict = val.as_dictionary().ok_or_else(|| {
            ImageMounterError::Protocol("BuildManifest is not a dictionary".into())
        })?;

        let identities = dict
            .get("BuildIdentities")
            .and_then(|v| v.as_array())
            .ok_or_else(|| ImageMounterError::Protocol("missing BuildIdentities array".into()))?;

        let build_identities = identities
            .iter()
            .filter_map(|v| v.as_dictionary().cloned())
            .collect();

        Ok(Self { build_identities })
    }

    /// Find the matching BuildIdentity for a device's board ID and chip ID.
    ///
    /// `board_id` and `chip_id` come from the device's personalization identifiers.
    pub fn find_identity(
        &self,
        board_id: u64,
        chip_id: u64,
    ) -> Result<&plist::Dictionary, ImageMounterError> {
        for identity in &self.build_identities {
            // Skip identities without board/chip IDs (such as the Cryptex1 entry).
            let (Some(id_board), Some(id_chip)) = (
                get_int_value(identity, "ApBoardID"),
                get_int_value(identity, "ApChipID"),
            ) else {
                continue;
            };

            if id_board == board_id && id_chip == chip_id {
                return Ok(identity);
            }
        }

        Err(ImageMounterError::Protocol(format!(
            "device (board_id={board_id:#x}, chip_id={chip_id:#x}) is not listed in the PersonalizedDMG BuildManifest.plist; use Cryptex DDI on iOS 26.4+"
        )))
    }
}

/// Extract an integer value from a plist dictionary.
/// Handles both Integer and String representations (hex "0x8030" or decimal).
fn get_int_value(dict: &plist::Dictionary, key: &str) -> Option<u64> {
    match dict.get(key)? {
        plist::Value::Integer(n) => n.as_unsigned(),
        plist::Value::String(s) => {
            if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                u64::from_str_radix(hex, 16).ok()
            } else {
                s.parse().ok()
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plist::Value;

    fn identity(board: Option<Value>, chip: Option<Value>, tag: &str) -> plist::Dictionary {
        let mut dict = plist::Dictionary::new();
        if let Some(board) = board {
            dict.insert("ApBoardID".into(), board);
        }
        if let Some(chip) = chip {
            dict.insert("ApChipID".into(), chip);
        }
        dict.insert("Tag".into(), Value::String(tag.into()));
        dict
    }

    #[test]
    fn find_identity_requires_exact_board_and_chip_match() {
        let manifest = BuildManifest {
            build_identities: vec![
                identity(None, None, "cryptex"),
                identity(
                    Some(Value::String("0x04".into())),
                    Some(Value::String("0x8120".into())),
                    "wrong-board",
                ),
                identity(
                    Some(Value::Integer(0x06.into())),
                    Some(Value::String("0x8120".into())),
                    "exact",
                ),
            ],
        };

        let matched = manifest.find_identity(0x06, 0x8120).unwrap();
        assert_eq!(matched.get("Tag").and_then(Value::as_string), Some("exact"));

        let err = manifest.find_identity(0x08, 0x8120).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("PersonalizedDMG"));
        assert!(message.contains("Cryptex DDI"));
        assert!(message.contains("26.4+"));
    }

    #[test]
    fn find_identity_skips_entries_missing_board_or_chip_even_at_u64_max() {
        let manifest = BuildManifest {
            build_identities: vec![identity(None, None, "cryptex")],
        };
        assert!(manifest.find_identity(u64::MAX, u64::MAX).is_err());
    }
}
