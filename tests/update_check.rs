//! 与遥测原型一样仅由测试编译，不接入应用。
#[path = "../src/update_check.rs"]
mod update_check;
use update_check::{Package, Policy, Release};

#[test]
fn update_check_is_opt_in_and_throttled() {
    let mut p = Policy::default();
    assert!(!p.due());
    p.enabled = true;
    assert!(p.due());
    p.since_last_attempt = Some(std::time::Duration::from_secs(3600));
    assert!(!p.due());
}

#[test]
fn only_newer_stable_matching_packages_are_offered() {
    let mut data = serde_json::json!({"tag_name":"v0.10.0","draft":false,"prerelease":false,
        "assets":[{"name":"EasiCam-Setup-0.10.0.exe"},{"name":"SHA256SUMS.txt"}]});
    let candidate = |json: &serde_json::Value, current: &str, kind| {
        serde_json::from_value::<Release>(json.clone())
            .unwrap()
            .candidate(current, kind)
    };
    assert!(candidate(&data, "0.9.0", Package::Installer).is_some());
    assert!(candidate(&data, "0.10.0", Package::Installer).is_none());
    assert!(candidate(&data, "0.9.0", Package::Portable).is_none());
    data["prerelease"] = true.into();
    assert!(candidate(&data, "0.9.0", Package::Installer).is_none());
    data["prerelease"] = false.into();
    data["assets"].as_array_mut().unwrap().pop();
    assert!(candidate(&data, "0.9.0", Package::Installer).is_none());
}
