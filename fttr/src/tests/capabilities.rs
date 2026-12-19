use serde_json::Value;
use std::process::Command;

#[test]
fn capabilities_offline_queries_agree_without_controller_initialization() {
    let query = |binary: &str, args: &[&str]| {
        let output = Command::new(binary)
            .args(args)
            // An enabled MQTT daemon would fail startup with this value.
            .env("FTTR_MQTT_LAN_ADDR", "not-an-ip")
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output);
        assert!(output.stderr.is_empty(), "{:?}", output);
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let daemon = query(env!("CARGO_BIN_EXE_fttrd"), &["--capabilities"]);
    let compiled = serde_json::to_value(openwrt_fttr::capabilities::compiled()).unwrap();
    assert_eq!(compiled, daemon);
    assert_eq!(daemon["version"], env!("CARGO_PKG_VERSION"));

    let mut active_features = Vec::new();
    for (enabled, name) in [
        (
            cfg!(feature = "platform-h3c-hm2004-du"),
            "platform-h3c-hm2004-du",
        ),
        (
            cfg!(feature = "platform-fiberhome-an4475-g2"),
            "platform-fiberhome-an4475-g2",
        ),
        (
            cfg!(feature = "platform-tianyi-tyfza1"),
            "platform-tianyi-tyfza1",
        ),
        (cfg!(feature = "device-hl202"), "device-hl202"),
        (cfg!(feature = "device-hwtc"), "device-hwtc"),
        (cfg!(feature = "device-star"), "device-star"),
        (cfg!(feature = "device-zte"), "device-zte"),
        (cfg!(feature = "device-scty"), "device-scty"),
        (cfg!(feature = "device-fiberhome"), "device-fiberhome"),
        (cfg!(feature = "device-realtek"), "device-realtek"),
        (cfg!(feature = "device-umzq"), "device-umzq"),
        (cfg!(feature = "device-cmiot"), "device-cmiot"),
        (cfg!(feature = "acs"), "acs"),
        (cfg!(feature = "acs-bridge"), "acs-bridge"),
        (cfg!(feature = "mqtt"), "mqtt"),
        (cfg!(feature = "mqtt-bridge"), "mqtt-bridge"),
        (cfg!(feature = "smartlink"), "smartlink"),
        (cfg!(feature = "npu"), "npu"),
    ] {
        if enabled {
            active_features.push(name);
        }
    }
    let mut build_args = vec![
        "build".to_string(),
        "--offline".to_string(),
        "--locked".to_string(),
        "--message-format=json".to_string(),
        "-p".to_string(),
        "fttrctl".to_string(),
        "--bin".to_string(),
        "fttrctl".to_string(),
        "--no-default-features".to_string(),
    ];
    if !active_features.is_empty() {
        build_args.push("--features".to_string());
        build_args.push(active_features.join(","));
    }
    let build_output = Command::new(env!("CARGO"))
        .args(&build_args)
        .output()
        .unwrap();
    assert!(build_output.status.success(), "{:?}", build_output);
    let executable = String::from_utf8_lossy(&build_output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|msg| msg["reason"] == "compiler-artifact" && msg["target"]["name"] == "fttrctl")
        .and_then(|msg| msg["executable"].as_str().map(str::to_owned))
        .expect("fttrctl executable path from cargo build");

    let cli = query(&executable, &["capabilities", "--json"]);
    assert_eq!(cli, daemon);
    assert_eq!(cli["schema_version"], 1);
    assert_eq!(cli["features"]["mqtt"], cfg!(feature = "mqtt"));
    assert_eq!(
        cli["features"]["mqtt-bridge"],
        cfg!(feature = "mqtt-bridge")
    );
    assert_eq!(cli["features"]["acs"], cfg!(feature = "acs"));
    assert_eq!(cli["features"]["acs-bridge"], cfg!(feature = "acs-bridge"));
    assert_eq!(cli["features"]["smartlink"], cfg!(feature = "smartlink"));
    assert_eq!(
        cli["features"]["device-hl202"],
        cfg!(feature = "device-hl202")
    );
    assert_eq!(
        cli["features"]["device-hwtc"],
        cfg!(feature = "device-hwtc")
    );
    assert_eq!(
        cli["pages"]["hl202"],
        cfg!(all(feature = "device-hl202", feature = "mqtt"))
            || cfg!(all(feature = "device-hwtc", feature = "smartlink"))
    );
    assert_eq!(
        cli["pages"]["config"],
        cfg!(feature = "acs")
            || (cfg!(feature = "device-hl202") && cfg!(feature = "mqtt"))
            || (cfg!(feature = "device-hwtc") && cfg!(feature = "smartlink"))
    );
    assert_eq!(
        cli["pages"]["sync"],
        cfg!(feature = "acs")
            || (cfg!(feature = "device-hl202") && cfg!(feature = "mqtt"))
            || (cfg!(feature = "device-hwtc") && cfg!(feature = "smartlink"))
    );
    for page in ["status", "about"] {
        assert_eq!(cli["pages"][page], true);
    }
    for page in ["hardware", "calibration"] {
        assert_eq!(
            cli["pages"][page],
            cfg!(any(
                feature = "platform-h3c-hm2004-du",
                feature = "platform-fiberhome-an4475-g2",
                feature = "platform-tianyi-tyfza1"
            ))
        );
    }
    let adapters = cli["adapters"]["omci"]
        .as_array()
        .expect("OMCI adapters array");
    let bootstrap = cli["adapters"]["bootstrap"]
        .as_array()
        .expect("bootstrap adapters array");
    let provisioning = cli["adapters"]["provisioning"]
        .as_array()
        .expect("provisioning adapters array");
    assert!(bootstrap.iter().any(|a| a["id"] == "none"));
    assert!(provisioning.iter().any(|a| a["id"] == "none"));
    assert_eq!(
        bootstrap.iter().any(|a| a["id"] == "manual-acs"),
        cfg!(feature = "acs")
    );
    assert_eq!(
        bootstrap.iter().any(|a| a["id"] == "hl202-mqtt-acs"),
        cfg!(all(
            feature = "acs",
            feature = "device-hl202",
            feature = "mqtt"
        ))
    );
    assert_eq!(
        provisioning.iter().any(|a| a["id"] == "hl202-mqtt"),
        cfg!(all(feature = "device-hl202", feature = "mqtt"))
    );
    assert!(!provisioning.iter().any(|a| a["id"] == "k155-smartlink"));
    assert_eq!(
        provisioning.iter().any(|a| a["id"] == "hwtc-smartlink"),
        cfg!(all(feature = "device-hwtc", feature = "smartlink"))
    );
    assert_eq!(
        provisioning
            .iter()
            .any(|a| a["id"] == "vendor-cu-parent-vlan"),
        cfg!(feature = "acs")
    );
    assert_eq!(
        cli["features"]["device-scty"],
        cfg!(feature = "device-scty")
    );
    assert_eq!(
        adapters.iter().any(|a| a["id"] == "scty"),
        cfg!(feature = "device-scty")
    );
    assert!(adapters.iter().any(|a| a["id"] == "generic"));
    if cfg!(feature = "device-hl202") {
        assert!(adapters.iter().any(|a| a["id"] == "hl202"));
    }
    if cfg!(feature = "device-hwtc") {
        assert!(adapters.iter().any(|a| a["id"] == "hwtc"));
    }
    if cfg!(feature = "device-star") {
        assert!(adapters.iter().any(|a| a["id"] == "star"));
    }
}
