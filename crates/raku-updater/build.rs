//! Publishes `SUPublicEDKey` from the macOS Info.plist as a compile-time
//! constant for the Linux and Windows updaters.

fn main() {
    const PLIST: &str = "../../resources/Info.plist";
    const KEY: &str = "<key>SUPublicEDKey</key>";

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={PLIST}");

    let plist = std::fs::read_to_string(PLIST).expect("read the app Info.plist");
    let value = plist
        .split_once(KEY)
        .and_then(|(_, rest)| rest.split_once("<string>"))
        .and_then(|(_, rest)| rest.split_once("</string>"))
        .map(|(value, _)| value.trim())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| panic!("{PLIST} has no SUPublicEDKey"));

    println!("cargo:rustc-env=RAKU_SPARKLE_PUBLIC_ED_KEY={value}");
}
