#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use dyna_connect_plugin::user_agent::device_name_from_user_agent;

#[test]
fn mobile_browsers_and_devices() {
    let safari_iphone = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_4 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.4 Mobile/15E148 Safari/604.1";
    assert_eq!(device_name_from_user_agent(safari_iphone), "Safari on iPhone");

    let chrome_iphone = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_4 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) CriOS/123.0.6312.52 Mobile/15E148 Safari/604.1";
    assert_eq!(device_name_from_user_agent(chrome_iphone), "Chrome on iPhone");

    let safari_ipad = "Mozilla/5.0 (iPad; CPU OS 17_4 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.4 Mobile/15E148 Safari/604.1";
    assert_eq!(device_name_from_user_agent(safari_ipad), "Safari on iPad");

    let chrome_android = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/123.0.0.0 Mobile Safari/537.36";
    assert_eq!(
        device_name_from_user_agent(chrome_android),
        "Chrome on Android"
    );

    let edge_ios = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) EdgiOS/123.0.0.0 Mobile/15E148 Safari/605.1.15";
    assert_eq!(device_name_from_user_agent(edge_ios), "Edge on iPhone");
}

#[test]
fn desktop_browsers_and_fallbacks() {
    let chrome_mac = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/123.0.0.0 Safari/537.36";
    assert_eq!(device_name_from_user_agent(chrome_mac), "Chrome on Mac");

    let firefox_linux =
        "Mozilla/5.0 (X11; Ubuntu; Linux x86_64; rv:124.0) Gecko/20100101 Firefox/124.0";
    assert_eq!(
        device_name_from_user_agent(firefox_linux),
        "Firefox on Linux"
    );

    let edge_win = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/123.0.0.0 Safari/537.36 Edg/123.0.0.0";
    assert_eq!(device_name_from_user_agent(edge_win), "Edge on Windows");

    let opera_mac = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/123.0.0.0 Safari/537.36 OPR/109.0.0.0";
    assert_eq!(device_name_from_user_agent(opera_mac), "Opera on Mac");

    let chrome_cros = "Mozilla/5.0 (X11; CrOS x86_64 14541.0.0) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/123.0.0.0 Safari/537.36";
    assert_eq!(
        device_name_from_user_agent(chrome_cros),
        "Chrome on Chromebook"
    );

    assert_eq!(device_name_from_user_agent("iPhone"), "iPhone");
    assert_eq!(device_name_from_user_agent("Firefox/124.0"), "Firefox");
    assert_eq!(device_name_from_user_agent(""), "Browser");
    assert_eq!(device_name_from_user_agent("   "), "Browser");
    assert_eq!(device_name_from_user_agent("curl/8.6.0"), "Browser");
}
