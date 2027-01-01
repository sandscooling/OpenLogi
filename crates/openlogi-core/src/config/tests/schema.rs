use std::collections::BTreeSet;

use super::*;

#[test]
fn config_keys_preserve_released_spellings_and_exact_identity() {
    let source = r#"schema_version = 13
selected_device = "serial:MiXeD"
[devices."serial:MiXeD"]
host_switch_targets = ["Legacy Model", "serial:mixed"]
[devices."serial:mixed"]
enabled = false
[devices."Legacy Model"]
"#;
    let config: Config = toml::from_str(source).expect("released string keys");
    let physical =
        crate::device_order::PhysicalDeviceKey::parse("serial:MiXeD").expect("physical serial key");
    let key = ConfigKey::from(physical.clone());
    assert_eq!(key, physical.as_ref().clone());
    assert_eq!(config.selected_device(), Some(&key));
    assert!(config.device(&key).enabled);
    assert!(
        !config
            .device(&ConfigKey::legacy_model("serial:mixed"))
            .enabled
    );
    assert_eq!(
        config
            .devices
            .keys()
            .map(ConfigKey::as_str)
            .collect::<Vec<_>>(),
        ["Legacy Model", "serial:MiXeD", "serial:mixed"]
    );
    assert_eq!(
        config
            .device(&key)
            .host_switch_targets
            .iter()
            .map(ConfigKey::as_str)
            .collect::<Vec<_>>(),
        ["Legacy Model", "serial:mixed"]
    );
    let encoded = toml::to_string(&config).expect("serialize keys");
    let value: toml::Value = toml::from_str(&encoded).expect("saved TOML");
    let original: toml::Value = toml::from_str(source).expect("original TOML");
    assert_eq!(value["selected_device"], original["selected_device"]);
    assert_eq!(
        value["devices"]
            .as_table()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        original["devices"]
            .as_table()
            .unwrap()
            .keys()
            .collect::<Vec<_>>()
    );
    assert_eq!(
        value["devices"]["serial:MiXeD"]["host_switch_targets"],
        original["devices"]["serial:MiXeD"]["host_switch_targets"]
    );
    let keys = std::collections::HashSet::from([
        key.clone(),
        ConfigKey::legacy_model("serial:mixed"),
        key,
    ]);
    assert_eq!(keys.len(), 2);
}

#[test]
fn rejects_next_schema_version_but_accepts_v1() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    let future = SCHEMA_VERSION + 1;
    fs::write(&path, format!("schema_version = {future}\n")).expect("write");
    let error = Config::load_from_path(&path).expect_err("next schema should fail");
    assert_matches!(
        error,
        ConfigError::UnsupportedSchemaVersion { found, .. } if found == future
    );

    fs::write(&path, "schema_version = 1\n").expect("write");
    assert!(
        Config::load_from_path(&path).is_ok(),
        "v1 should still load"
    );
}

#[test]
fn future_version_is_rejected_before_incompatible_fields_are_parsed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    fs::write(
        &path,
        "schema_version = 99\n[app_settings]\nthumbwheel_sensitivity = \"future\"\n",
    )
    .expect("write");
    assert_matches!(
        Config::load_from_path(&path).expect_err("future schema must fail by version"),
        ConfigError::UnsupportedSchemaVersion { found: 99, .. }
    );
}

#[test]
fn v9_without_disabled_keys_loads_and_a_save_stamps_the_current_schema() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    fs::write(
        &path,
        "schema_version = 9\n[devices.keyboard]\nfn_lock = true\n",
    )
    .expect("write v9 config");

    let (mut config, mut file) = ConfigFile::load_from_path(&path).expect("load v9 config");
    assert_eq!(config.schema_version, SCHEMA_VERSION);
    assert_eq!(
        config
            .device(&ConfigKey::legacy_model("keyboard"))
            .disabled_keys
            .as_ref(),
        None
    );

    let disabled_keys = BTreeSet::from([DisableKey::CapsLock, DisableKey::WindowsCommand]);
    config.edit_device(&ConfigKey::legacy_model("keyboard"), |device| {
        device.disabled_keys = Some(disabled_keys.clone());
    });
    file.save(&config).expect("save v10 config");

    let saved = fs::read_to_string(&path).expect("read saved config");
    assert!(
        saved.starts_with(&format!("schema_version = {SCHEMA_VERSION}\n")),
        "saved header: {saved}"
    );
    let reloaded = Config::load_from_path(&path).expect("reload v10 config");
    assert_eq!(
        reloaded
            .device(&ConfigKey::legacy_model("keyboard"))
            .disabled_keys
            .as_ref(),
        Some(&disabled_keys)
    );
}

#[test]
fn v10_without_click_lock_loads_and_a_save_stamps_the_current_schema() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    fs::write(
        &path,
        "schema_version = 10\n[app_settings]\nsmooth_scroll = true\n",
    )
    .expect("write v10 config");

    let (mut config, mut file) = ConfigFile::load_from_path(&path).expect("load v10 config");
    assert_eq!(config.schema_version, SCHEMA_VERSION);
    assert_eq!(config.app_settings.click_lock, ClickLock::default());
    assert_eq!(config.flow, FlowConfig::default());

    config.app_settings.click_lock.enabled = true;
    file.save(&config).expect("save migrated config");

    let saved = fs::read_to_string(&path).expect("read saved config");
    assert!(
        saved.starts_with(&format!("schema_version = {SCHEMA_VERSION}\n")),
        "saved: {saved}"
    );
    assert!(
        saved.contains("[app_settings.click_lock]"),
        "saved: {saved}"
    );
    let reloaded = Config::load_from_path(&path).expect("reload migrated config");
    assert!(reloaded.app_settings.click_lock.enabled);
    assert!(reloaded.app_settings.smooth_scroll);
}

/// The live config this fork's v12 builds wrote: click lock and chords stay as
/// they were, and the later steps add only their defaults.
#[test]
fn v12_with_click_lock_and_chords_keeps_them_and_gets_the_flow_defaults() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    fs::write(
        &path,
        "schema_version = 12\n\
         [app_settings.click_lock]\n\
         enabled = true\n\
         hold_ms = 1500\n\n\
         [app_settings.chords]\n\
         window_ms = 80\n\n\
         [devices.mouse.chords]\n\
         \"Back+Forward\" = \"Copy\"\n\n\
         [devices.mouse.per_app_chords.app]\n\
         \"Back+Forward\" = \"Paste\"\n",
    )
    .expect("write v12 config");
    let chord: crate::binding::ChordId = "Back+Forward".parse().expect("chord");

    let (config, mut file) = ConfigFile::load_from_path(&path).expect("load v12 config");
    let check = |config: &Config| {
        assert_eq!(config.schema_version, SCHEMA_VERSION);
        assert!(config.app_settings.click_lock.enabled);
        assert_eq!(u16::from(config.app_settings.click_lock.hold_ms), 1500);
        assert_eq!(u16::from(config.app_settings.chords.window_ms), 80);
        let device = &config.devices["mouse"];
        assert_eq!(device.chords.get(&chord), Some(&Action::Copy));
        assert_eq!(
            device.per_app_chords["app"].get(&chord),
            Some(&Action::Paste)
        );
        assert_eq!(config.flow, FlowConfig::default());
    };
    check(&config);

    file.save(&config).expect("save migrated config");
    let saved = fs::read_to_string(&path).expect("read saved config");
    assert!(
        saved.starts_with(&format!("schema_version = {SCHEMA_VERSION}\n")),
        "saved: {saved}"
    );
    check(&Config::load_from_path(&path).expect("reload migrated config"));
}

/// Upstream numbers its Flow step v11, this fork's click lock. Its file carries
/// `[flow]` and nothing of click lock, and every field parses at any supported
/// version, so it loads with Flow intact and click lock off.
#[test]
fn a_v11_file_from_an_upstream_build_keeps_its_flow() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    fs::write(
        &path,
        "schema_version = 11\n\
         [flow]\n\
         enabled = true\n\
         require_modifier = true\n",
    )
    .expect("write upstream v11 config");

    let config = Config::load_from_path(&path).expect("load upstream v11 config");
    assert_eq!(config.schema_version, SCHEMA_VERSION);
    assert!(config.flow.enabled);
    assert!(config.flow.require_modifier);
    assert_eq!(config.app_settings.click_lock, ClickLock::default());
}

/// The live config this fork's v13 builds wrote: click lock, chords, per-app
/// chords and Flow stay as they were. Upstream's v13 means drag holds, which
/// are v15 here, so the version stamped on the file must not decide anything.
#[test]
fn v13_with_click_lock_chords_and_flow_loads_with_nothing_lost() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    fs::write(
        &path,
        "schema_version = 13\n\
         [app_settings]\n\
         smooth_scroll = true\n\n\
         [app_settings.click_lock]\n\
         enabled = true\n\
         hold_ms = 1500\n\n\
         [app_settings.chords]\n\
         window_ms = 80\n\n\
         [flow]\n\
         enabled = true\n\
         require_modifier = true\n\n\
         [devices.mouse.bindings]\n\
         Back = \"Copy\"\n\
         Forward = { click = \"Paste\", wheel = \"HorizontalScroll\" }\n\n\
         [devices.mouse.chords]\n\
         \"Back+Forward\" = \"Cut\"\n\n\
         [devices.mouse.per_app_chords.app]\n\
         \"Back+Forward\" = \"None\"\n\
         \"MiddleClick+Back\" = \"Undo\"\n",
    )
    .expect("write v13 config");
    let side: crate::binding::ChordId = "Back+Forward".parse().expect("chord");
    let middle: crate::binding::ChordId = "MiddleClick+Back".parse().expect("chord");

    let check = |config: &Config| {
        assert_eq!(config.schema_version, SCHEMA_VERSION);
        assert!(config.app_settings.smooth_scroll);
        assert!(config.app_settings.click_lock.enabled);
        assert_eq!(u16::from(config.app_settings.click_lock.hold_ms), 1500);
        assert_eq!(u16::from(config.app_settings.chords.window_ms), 80);
        assert!(config.flow.enabled);
        assert!(config.flow.require_modifier);
        assert_eq!(config.flow.clipboard, FlowConfig::default().clipboard);
        let device = &config.devices["mouse"];
        assert_eq!(
            device.bindings,
            BTreeMap::from([
                (ButtonId::Back, Action::Copy.into()),
                (
                    ButtonId::Forward,
                    Binding::WheelHold(crate::binding::WheelHoldBinding::horizontal_scroll(
                        Action::Paste
                    ))
                ),
            ])
        );
        assert_eq!(device.chords, BTreeMap::from([(side, Action::Cut)]));
        assert_eq!(
            device.per_app_chords,
            BTreeMap::from([(
                "app".into(),
                BTreeMap::from([(side, Action::None), (middle, Action::Undo)])
            )])
        );
    };
    let (config, mut file) = ConfigFile::load_from_path(&path).expect("load v13 config");
    check(&config);
    file.save(&config).expect("save migrated config");
    let saved = fs::read_to_string(&path).expect("read saved config");
    assert!(
        saved.starts_with(&format!("schema_version = {SCHEMA_VERSION}\n")),
        "saved: {saved}"
    );
    check(&Config::load_from_path(&path).expect("reload migrated config"));
}

/// Upstream numbers its drag-hold step v13, this fork's Flow step. Its file
/// loads all the same, with the drag hold intact.
#[test]
fn a_v13_file_from_an_upstream_build_keeps_its_drag_hold() {
    use crate::binding::HeldDrag;

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    fs::write(
        &path,
        "schema_version = 13\n\
         [devices.mouse.bindings]\n\
         Back = { click = \"Copy\", drag = \"TwoFingerSwipe\" }\n",
    )
    .expect("write upstream v13 config");

    let config = Config::load_from_path(&path).expect("load upstream v13 config");
    assert_eq!(config.schema_version, SCHEMA_VERSION);
    assert_eq!(
        config
            .device(&ConfigKey::legacy_model("mouse"))
            .drag_hold(ButtonId::Back),
        Some(HeldDrag::TwoFingerSwipe)
    );
}

#[test]
fn a_v14_file_keeps_its_settings_when_a_drag_hold_moves_it_to_the_current_schema() {
    use crate::binding::{DragHoldBinding, HeldDrag, WheelHoldBinding};
    use crate::config::MicrophoneIndicatorPosition;

    const KEY: &str = "unit:4f4c4401";

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    fs::write(
        &path,
        r#"schema_version = 14
[app_settings]
microphone_mute_indicator = true
microphone_indicator_position = "bottom_left"
[flow]
clipboard = false
[devices."unit:4f4c4401".bindings]
Back = "MouseButton6"
Forward = { click = "Copy", wheel = "HorizontalScroll" }
"#,
    )
    .expect("write v14 config");

    let (mut config, mut file) = ConfigFile::load_from_path(&path).expect("load v14 config");
    config.edit_device(&ConfigKey::legacy_model(KEY), |device| {
        device.set_drag_hold(ButtonId::Back, Some(HeldDrag::TwoFingerSwipe));
    });
    file.save(&config).expect("save the current schema");

    let saved = fs::read_to_string(&path).expect("read saved config");
    assert!(
        saved.starts_with(&format!("schema_version = {SCHEMA_VERSION}\n")),
        "saved header: {saved}"
    );
    let reloaded = Config::load_from_path(&path).expect("reload the current schema");
    assert!(reloaded.app_settings.microphone_mute_indicator);
    assert_eq!(
        reloaded.app_settings.microphone_indicator_position,
        MicrophoneIndicatorPosition::BottomLeft
    );
    assert!(!reloaded.flow.clipboard);
    assert_eq!(
        reloaded.device(&ConfigKey::legacy_model(KEY)).bindings,
        BTreeMap::from([
            (
                ButtonId::Back,
                Binding::DragHold(DragHoldBinding::new(
                    Action::MouseButton6,
                    HeldDrag::TwoFingerSwipe
                ))
            ),
            (
                ButtonId::Forward,
                Binding::WheelHold(WheelHoldBinding::horizontal_scroll(Action::Copy))
            ),
        ])
    );
}

#[test]
fn schema_version_zero_is_rejected() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("config.toml");
    fs::write(&path, "schema_version = 0\n").expect("write config");

    assert!(matches!(
        Config::load_from_path(&path),
        Err(ConfigError::UnsupportedSchemaVersion { found: 0, .. })
    ));
}

#[test]
fn current_schema_rejects_unknown_and_obsolete_fields() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    fs::write(
        &path,
        "schema_version = 6\n[app_settings]\nthumbwheel_sensitivty = 14\n",
    )
    .expect("write typo");
    assert_matches!(
        Config::load_from_path(&path).expect_err("typo must fail"),
        ConfigError::Parse { .. }
    );

    fs::write(
        &path,
        r#"schema_version = 6
[devices.mouse.identity]
display_name = "Mouse"
kind = "mouse"
capabilities = { buttons = true, pointer = true, lighting = false, scroll_inversion = false, typo = true }
"#,
    )
    .expect("write nested typo");
    assert_matches!(
        Config::load_from_path(&path).expect_err("nested typo must fail"),
        ConfigError::Parse { .. }
    );

    fs::write(
        &path,
        "schema_version = 11\n[app_settings.click_lock]\nhold = 1000\n",
    )
    .expect("write click lock typo");
    assert_matches!(
        Config::load_from_path(&path).expect_err("click lock typo must fail"),
        ConfigError::Parse { .. }
    );

    fs::write(
        &path,
        "schema_version = 6\n[devices.mouse]\ngesture_owner = \"Off\"\n",
    )
    .expect("write obsolete field");
    assert_matches!(
        Config::load_from_path(&path).expect_err("current-schema legacy field must fail"),
        ConfigError::ObsoleteField { .. }
    );
}

#[test]
fn persisted_numeric_contracts_reject_unsafe_values() {
    for body in [
        "schema_version = 6\n[app_settings]\nthumbwheel_sensitivity = 0\n",
        "schema_version = 6\n[app_settings]\nthumbwheel_sensitivity = 101\n",
        "schema_version = 6\n[app_settings]\nthumbwheel_sensitivity = -2147483648\n",
        "schema_version = 6\n[app_settings]\nvertical_scroll_sensitivity = 0\n",
        "schema_version = 6\n[app_settings]\nvertical_scroll_sensitivity = 101\n",
        "schema_version = 6\n[app_settings]\nvertical_scroll_sensitivity = -2147483648\n",
        "schema_version = 11\n[app_settings.click_lock]\nhold_ms = 299\n",
        "schema_version = 11\n[app_settings.click_lock]\nhold_ms = 3001\n",
        "schema_version = 11\n[app_settings.click_lock]\nhold_ms = -1\n",
        "schema_version = 11\n[app_settings.click_lock]\nhold_ms = 65536\n",
        "schema_version = 6\n[devices.mouse]\nthumbwheel_sensitivity = -1\n",
        "schema_version = 6\n[devices.mouse]\ndpi = 65536\n",
        "schema_version = 6\n[devices.mouse]\ndpi_presets = [800, 70000]\n",
    ] {
        assert!(toml::from_str::<Config>(body).is_err(), "accepted: {body}");
    }
}
