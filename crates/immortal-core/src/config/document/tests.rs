use std::{collections::BTreeMap, error::Error};

use super::parse_current;
use crate::config::{ConfigError, MAX_CONFIG_BYTES, emit_config, parse_bytes, parse_str};

#[test]
fn env_alias_normalizes_scalars_and_emits_canonical_environment() -> Result<(), Box<dyn Error>> {
    let config = parse_str(
        "version: 2\ncommand: [/bin/true]\nenv:\n  DEBUG: 1\n  ENVIRONMENT: production\n  ENABLED: true\n",
    )?;
    assert_eq!(
        config.environment,
        BTreeMap::from([
            ("DEBUG".to_owned(), "1".to_owned()),
            ("ENABLED".to_owned(), "true".to_owned()),
            ("ENVIRONMENT".to_owned(), "production".to_owned()),
        ])
    );

    let emitted = emit_config(&config)?;
    assert!(emitted.lines().any(|line| line == "environment:"));
    assert!(!emitted.lines().any(|line| line == "env:"));
    Ok(())
}

#[test]
fn typed_fields_reject_quoted_scalars() -> Result<(), Box<dyn Error>> {
    let config =
        parse_str("version: 2\ncommand: [/bin/true]\nenabled: false\nstart_delay_seconds: 5\n")?;
    assert!(!config.enabled);
    assert_eq!(config.start_delay_seconds, 5);

    for source in [
        "version: \"2\"\ncommand: [/bin/true]\n",
        "version: 2\ncommand: [/bin/true]\nenabled: 'false'\n",
        "version: 2\ncommand: [/bin/true]\nstart_delay_seconds: \"5\"\n",
    ] {
        assert!(parse_str(source).is_err(), "accepted {source:?}");
    }
    Ok(())
}

#[test]
fn environment_preserves_quoted_and_uppercase_radix_text() -> Result<(), Box<dyn Error>> {
    let config =
        parse_str("version: 2\ncommand: [/bin/true]\nenv:\n  QUOTED: \"0x10\"\n  UPPER: 0X10\n")?;
    assert_eq!(
        config.environment,
        BTreeMap::from([
            ("QUOTED".to_owned(), "0x10".to_owned()),
            ("UPPER".to_owned(), "0X10".to_owned()),
        ])
    );
    Ok(())
}

/// Regression: unquoted values were read as YAML booleans and numbers and
/// written back, so `COUNTRY: NO` reached the service as `false`.
#[test]
fn environment_values_are_kept_as_written() -> Result<(), Box<dyn Error>> {
    for value in [
        "NO",
        "n",
        "y",
        "on",
        "True",
        "0xff",
        "0b101",
        "0o17",
        "1_000",
        "1.0",
        "010",
        "1e3",
        "-0",
        "+5",
        ".5",
        ".inf",
        "99999999999999999999",
        "2027-01-01",
        "12:30:45",
    ] {
        let source = format!("version: 2\ncommand: [/bin/true]\nenv:\n  KEY: {value}\n");
        let config = parse_str(&source)?;
        assert_eq!(
            config.environment.get("KEY").map(String::as_str),
            Some(value)
        );
        assert_eq!(parse_str(&emit_config(&config)?)?, config, "{value}");
    }
    for value in ["", "~", "null", "[a]", "{a: b}"] {
        let source = format!("version: 2\ncommand: [/bin/true]\nenv:\n  KEY: {value}\n");
        assert!(parse_str(&source).is_err(), "accepted {value:?}");
    }
    Ok(())
}

#[test]
fn scalars_reject_string_tags_and_uppercase_radix_in_typed_fields() {
    for source in [
        "version: ! 2\ncommand: [/bin/true]\n",
        "version: 2\ncommand: [/bin/true]\nstart_delay_seconds: ! 5\n",
        "version: 2\ncommand: [/bin/true]\nstart_delay_seconds: 0X5\n",
    ] {
        assert!(parse_str(source).is_err(), "accepted {source:?}");
    }
}

#[test]
fn tagged_field_names_are_rejected() {
    assert!(parse_str("version: 2\ncommand: [/bin/true]\n!x enabled: false\n").is_err());
}

#[test]
fn env_alias_rejects_duplicate_and_non_scalar_values() {
    let duplicate = parse_str(
        "version: 2\ncommand: [/bin/true]\nenv:\n  DEBUG: 1\nenvironment:\n  MODE: test\n",
    );
    assert!(duplicate.is_err());

    let nested = parse_str("version: 2\ncommand: [/bin/true]\nenv:\n  DEBUG: [one, two]\n");
    assert!(nested.is_err());
    let null = parse_str("version: 2\ncommand: [/bin/true]\nenv:\n  DEBUG: null\n");
    assert!(null.is_err());
}

#[test]
fn schema_selection_requires_explicit_version_two() {
    for legacy in [
        "cmd: /bin/true\n",
        "cmd: /bin/true\npid:\n  follow: /run/service.pid\n",
        "command: [/bin/true]\nrestart:\n  policy: never\n",
        "cmd: /bin/true\ncommand: [/bin/false]\n",
    ] {
        assert!(matches!(
            parse_str(legacy),
            Err(ConfigError::MissingVersion)
        ));
    }
    assert!(parse_str("cmd: /bin/true\n").is_err_and(|error| {
        error
            .to_string()
            .contains("INSTALL.md#definition-migration")
    }));
    assert!(matches!(
        parse_str("version: 1\ncmd: /bin/true\n"),
        Err(ConfigError::UnsupportedVersion(1))
    ));
    assert!(matches!(
        parse_str("version: 3\ncommand: [/bin/true]\n"),
        Err(ConfigError::UnsupportedVersion(3))
    ));
    assert!(matches!(
        parse_str("version: 2\ncommand: [/bin/true]\nfuture: value\n"),
        Err(ConfigError::Parse(_))
    ));
}

#[test]
fn rejects_unsupported_versions_and_multiple_documents() {
    assert!(
        parse_str("version: 2\ncommand: [/bin/true]\n---\nversion: 2\ncommand: [/bin/false]\n")
            .is_err()
    );
}

#[test]
fn rejects_duplicate_keys_excessive_depth_and_aliases() {
    assert!(matches!(
        parse_str("version: 2\ncommand: [/bin/true]\ncommand: [/bin/false]\n"),
        Err(ConfigError::Parse(_))
    ));

    let mut deeply_nested = "version: 2\ncommand: [/bin/true]\nfuture: ".to_owned();
    for _ in 0..40 {
        deeply_nested.push('[');
    }
    deeply_nested.push_str("value");
    for _ in 0..40 {
        deeply_nested.push(']');
    }
    assert!(matches!(
        parse_str(&deeply_nested),
        Err(ConfigError::Parse(_))
    ));

    let mut aliases = "version: 2\ncommand: [/bin/true]\nanchor: &value item\nfuture: [".to_owned();
    for position in 0..129 {
        if position != 0 {
            aliases.push_str(", ");
        }
        aliases.push_str("*value");
    }
    aliases.push_str("]\n");
    assert!(matches!(parse_str(&aliases), Err(ConfigError::Parse(_))));
}

#[test]
fn rejects_oversized_and_non_utf8_documents() {
    let oversized = vec![b'a'; MAX_CONFIG_BYTES + 1];
    assert!(matches!(
        parse_bytes(&oversized),
        Err(ConfigError::TooLarge { .. })
    ));
    assert!(matches!(parse_bytes(&[0xff]), Err(ConfigError::Parse(_))));
}

/// The version binding is enforced in release builds, not just asserted.
///
/// A `debug_assert` compiled away outside debug builds, so a decoder
/// reached with the wrong schema would have silently produced a document
/// built from another version's field meanings.
#[test]
fn parse_current_rejects_a_document_which_is_not_version_two() {
    assert!(matches!(
        parse_current("version: 4\ncommand: [/bin/true]\n"),
        Err(ConfigError::UnsupportedVersion(4))
    ));
}

/// The supported version still decodes.
#[test]
fn parse_current_accepts_version_two() -> Result<(), Box<dyn Error>> {
    let config = parse_current("version: 2\ncommand: [/bin/true]\n")?;
    assert_eq!(config.command, vec!["/bin/true".to_owned()]);
    Ok(())
}
