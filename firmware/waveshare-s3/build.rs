fn main() {
    embuild::espidf::sysenv::output();
    if std::env::var_os("CARGO_FEATURE_PANEL_TRACE").is_some() {
        println!("cargo:rustc-link-arg=-Wl,--wrap=esp_netif_receive");
    }
}
