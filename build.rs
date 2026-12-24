fn main() {
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    pkg_config::Config::new()
        .probe("opus")
        .expect("libopus not found via pkg-config");
}
