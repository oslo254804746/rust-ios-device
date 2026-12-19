crate::redaction::error_debug!(XctestRunError);

use std::collections::HashMap;
use std::path::Path;

use plist::Value;
use serde::Deserialize;

#[derive(thiserror::Error)]
pub enum XctestRunError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("plist parse error: {0}")]
    Plist(#[from] plist::Error),
    #[error("missing __xctestrun_metadata__.FormatVersion")]
    MissingFormatVersion,
    #[error("unsupported .xctestrun format version {0}")]
    UnsupportedFormatVersion(i64),
    #[error("the provided .xctestrun file does not contain any test configurations")]
    EmptyConfigurations,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SchemeData {
    #[serde(rename = "TestHostBundleIdentifier", default)]
    pub test_host_bundle_identifier: String,
    #[serde(rename = "TestBundlePath", default)]
    pub test_bundle_path: String,
    #[serde(rename = "SkipTestIdentifiers", default)]
    pub skip_test_identifiers: Vec<String>,
    #[serde(rename = "OnlyTestIdentifiers", default)]
    pub only_test_identifiers: Vec<String>,
    #[serde(rename = "IsUITestBundle", default)]
    pub is_ui_test_bundle: bool,
    #[serde(rename = "CommandLineArguments", default)]
    pub command_line_arguments: Vec<String>,
    #[serde(rename = "EnvironmentVariables", default)]
    pub environment_variables: HashMap<String, Value>,
    #[serde(rename = "TestingEnvironmentVariables", default)]
    pub testing_environment_variables: HashMap<String, Value>,
    #[serde(rename = "UITargetAppEnvironmentVariables", default)]
    pub ui_target_app_environment_variables: HashMap<String, Value>,
    #[serde(rename = "UITargetAppCommandLineArguments", default)]
    pub ui_target_app_command_line_arguments: Vec<String>,
    #[serde(rename = "UITargetAppPath", default)]
    pub ui_target_app_path: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TestConfiguration {
    #[serde(rename = "Name", default)]
    pub name: String,
    #[serde(rename = "TestTargets", default)]
    pub test_targets: Vec<SchemeData>,
}

pub fn parse_xctestrun_file(
    path: impl AsRef<Path>,
) -> Result<Vec<TestConfiguration>, XctestRunError> {
    let bytes = std::fs::read(path)?;
    parse_xctestrun_bytes(&bytes)
}

pub fn parse_xctestrun_bytes(bytes: &[u8]) -> Result<Vec<TestConfiguration>, XctestRunError> {
    let root = Value::from_reader_xml(bytes)
        .or_else(|_| Value::from_reader(std::io::Cursor::new(bytes)))?;
    let version = format_version(&root)?;
    match version {
        1 => parse_version_1(root),
        2 => parse_version_2(root),
        other => Err(XctestRunError::UnsupportedFormatVersion(other)),
    }
}

fn format_version(root: &Value) -> Result<i64, XctestRunError> {
    let dict = root
        .as_dictionary()
        .ok_or(XctestRunError::MissingFormatVersion)?;
    dict.get("__xctestrun_metadata__")
        .and_then(Value::as_dictionary)
        .and_then(|metadata| metadata.get("FormatVersion"))
        .and_then(Value::as_signed_integer)
        .ok_or(XctestRunError::MissingFormatVersion)
}

fn parse_version_1(root: Value) -> Result<Vec<TestConfiguration>, XctestRunError> {
    let dict = root
        .into_dictionary()
        .ok_or(XctestRunError::MissingFormatVersion)?;
    for (key, value) in dict {
        if key == "__xctestrun_metadata__" {
            continue;
        }

        let scheme: SchemeData = plist::from_value(&value)?;
        return Ok(vec![TestConfiguration {
            name: String::new(),
            test_targets: vec![scheme],
        }]);
    }

    Err(XctestRunError::EmptyConfigurations)
}

fn parse_version_2(root: Value) -> Result<Vec<TestConfiguration>, XctestRunError> {
    #[derive(Deserialize)]
    struct Version2Root {
        #[serde(rename = "TestConfigurations", default)]
        test_configurations: Vec<TestConfiguration>,
    }

    let parsed: Version2Root = plist::from_value(&root)?;
    if parsed.test_configurations.is_empty() {
        return Err(XctestRunError::EmptyConfigurations);
    }
    Ok(parsed.test_configurations)
}

/// Select `TestConfigurations` using `xcodebuild` / `go-ios` precedence:
///
/// 1. When both `only` and `skip` are empty, or for format v1 files (a single
///    unnamed configuration), return all configurations in file order.
/// 2. If `only` is non-empty, validate that every requested name is defined
///    (returning an `InvalidInput` error otherwise) and keep matching entries
///    in file order.
/// 3. Remove any configuration whose name is present in `skip`.
/// 4. If no configurations remain, return an `InvalidInput` error.
pub fn select_test_configurations(
    configurations: &[TestConfiguration],
    only: &[String],
    skip: &[String],
) -> Result<Vec<TestConfiguration>, XctestRunError> {
    let no_options = only.is_empty() && skip.is_empty();
    let format_version_1 = configurations.len() == 1 && configurations[0].name.is_empty();
    if no_options || format_version_1 {
        return Ok(configurations.to_vec());
    }

    let defined_names: Vec<&str> = configurations.iter().map(|c| c.name.as_str()).collect();
    for requested in only {
        if !defined_names.contains(&requested.as_str()) {
            return Err(XctestRunError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "test configuration {requested:?} isn't defined in the xctestrun file, it defines: {}",
                    defined_names.join(", ")
                ),
            )));
        }
    }

    let selected: Vec<TestConfiguration> = configurations
        .iter()
        .filter(|configuration| {
            let wanted = only.is_empty() || only.iter().any(|name| name == &configuration.name);
            let skipped = skip.iter().any(|name| name == &configuration.name);
            wanted && !skipped
        })
        .cloned()
        .collect();

    if selected.is_empty() {
        return Err(XctestRunError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "there are no test configurations left to run",
        )));
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_1_xctestrun() {
        let plist = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>DemoApp</key>
  <dict>
    <key>TestHostBundleIdentifier</key><string>com.example.DemoAppUITests.xctrunner</string>
    <key>TestBundlePath</key><string>DemoAppUITests.xctest</string>
    <key>IsUITestBundle</key><true/>
    <key>CommandLineArguments</key><array><string>-ApplePersistenceIgnoreState</string></array>
  </dict>
  <key>__xctestrun_metadata__</key>
  <dict><key>FormatVersion</key><integer>1</integer></dict>
</dict>
</plist>"#;

        let configs = parse_xctestrun_bytes(plist).unwrap();
        assert_eq!(configs.len(), 1);
        assert_eq!(
            configs[0].test_targets[0].test_host_bundle_identifier,
            "com.example.DemoAppUITests.xctrunner"
        );
        assert!(configs[0].test_targets[0].is_ui_test_bundle);
    }

    #[test]
    fn parses_version_2_xctestrun() {
        let plist = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>TestConfigurations</key>
  <array>
    <dict>
      <key>Name</key><string>UITests</string>
      <key>TestTargets</key>
      <array>
        <dict>
          <key>TestHostBundleIdentifier</key><string>com.example.DemoAppUITests.xctrunner</string>
          <key>TestBundlePath</key><string>DemoAppUITests.xctest</string>
          <key>IsUITestBundle</key><true/>
        </dict>
      </array>
    </dict>
  </array>
  <key>__xctestrun_metadata__</key>
  <dict><key>FormatVersion</key><integer>2</integer></dict>
</dict>
</plist>"#;

        let configs = parse_xctestrun_bytes(plist).unwrap();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].name, "UITests");
        assert_eq!(
            configs[0].test_targets[0].test_bundle_path,
            "DemoAppUITests.xctest"
        );
    }

    #[test]
    fn parses_ui_target_app_command_line_arguments() {
        let plist = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>DemoApp</key>
  <dict>
    <key>TestHostBundleIdentifier</key><string>com.example.DemoAppUITests.xctrunner</string>
    <key>TestBundlePath</key><string>DemoAppUITests.xctest</string>
    <key>IsUITestBundle</key><true/>
    <key>UITargetAppCommandLineArguments</key>
    <array>
      <string>-AppleLanguages</string>
      <string>(en)</string>
    </array>
  </dict>
  <key>__xctestrun_metadata__</key>
  <dict><key>FormatVersion</key><integer>1</integer></dict>
</dict>
</plist>"#;

        let configs = parse_xctestrun_bytes(plist).unwrap();
        assert_eq!(
            configs[0].test_targets[0].ui_target_app_command_line_arguments,
            vec!["-AppleLanguages".to_string(), "(en)".to_string()]
        );
    }

    fn config(name: &str) -> TestConfiguration {
        TestConfiguration {
            name: name.to_string(),
            test_targets: Vec::new(),
        }
    }

    fn names(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| (*s).to_string()).collect()
    }

    fn selected_names(configs: &[TestConfiguration]) -> Vec<&str> {
        configs.iter().map(|c| c.name.as_str()).collect()
    }

    #[test]
    fn select_test_configurations_follows_xcodebuild_precedence() {
        let configs = vec![config("First"), config("Second"), config("Third")];

        let all = select_test_configurations(&configs, &[], &[]).unwrap();
        assert_eq!(selected_names(&all), vec!["First", "Second", "Third"]);

        // `only` preserves file order and deduplicates repeated names.
        let only = select_test_configurations(&configs, &names(&["Third", "First", "First"]), &[])
            .unwrap();
        assert_eq!(selected_names(&only), vec!["First", "Third"]);

        // `skip` ignores unknown names and filters out known names.
        let skipped =
            select_test_configurations(&configs, &[], &names(&["Second", "Unknown"])).unwrap();
        assert_eq!(selected_names(&skipped), vec!["First", "Third"]);

        // `only` then `skip` (skip wins when both specify the same name).
        let both =
            select_test_configurations(&configs, &names(&["First", "Second"]), &names(&["Second"]))
                .unwrap();
        assert_eq!(selected_names(&both), vec!["First"]);

        // Format v1 (single unnamed configuration) ignores configuration filters.
        let v1 = vec![config("")];
        let v1_selected =
            select_test_configurations(&v1, &names(&["Nope"]), &names(&["Nope"])).unwrap();
        assert_eq!(selected_names(&v1_selected), vec![""]);
    }

    #[test]
    fn select_test_configurations_rejects_unknown_only_and_empty_result_as_invalid_input() {
        let configs = vec![config("Alpha"), config("Beta")];

        let unknown_err =
            select_test_configurations(&configs, &names(&["Missing"]), &[]).unwrap_err();
        assert_eq!(
            crate::classify_error(&unknown_err),
            crate::ErrorClass::InvalidInput
        );
        assert!(unknown_err.to_string().contains("Missing"));
        assert!(unknown_err.to_string().contains("Alpha, Beta"));

        let skip_wins_err =
            select_test_configurations(&configs, &names(&["Alpha"]), &names(&["Alpha"]))
                .unwrap_err();
        assert_eq!(
            crate::classify_error(&skip_wins_err),
            crate::ErrorClass::InvalidInput
        );

        let skip_all_err =
            select_test_configurations(&configs, &[], &names(&["Alpha", "Beta"])).unwrap_err();
        assert_eq!(
            crate::classify_error(&skip_all_err),
            crate::ErrorClass::InvalidInput
        );
    }
}
