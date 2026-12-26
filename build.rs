fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // With nothing explicitly exported, MinGW's linker exports every internal
    // symbol of the cdylib, and a debug build has more than the 65,535 a DLL
    // can hold ("export ordinal too large").
    let target = std::env::var("TARGET").unwrap_or_default();
    if target.ends_with("windows-gnu") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,--exclude-all-symbols");
    }
}
