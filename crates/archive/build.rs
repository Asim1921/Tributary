// UnRAR's source calls the registry and Windows' random numbers through advapi32, which
// unrar_sys doesn't link itself.
fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rustc-link-lib=advapi32");
    }
}
