fn main() {
    #[cfg(target_os = "linux")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        if cfg!(feature = "native-codecs") {
            probe("opus");
            probe("wavpack");
        }
        if cfg!(feature = "retro-codecs") {
            probe("libopenmpt");
            probe("libgme");
        }
    }
}

#[cfg(target_os = "linux")]
fn probe(name: &str) {
    pkg_config::Config::new()
        .statik(false)
        .probe(name)
        .unwrap_or_else(|error| panic!("system codec library {name} is unavailable: {error}"));
}
