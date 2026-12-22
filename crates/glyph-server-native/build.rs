fn main() {
    // Target triple of this build, used to pick the matching release asset.
    let target = std::env::var("TARGET").unwrap();
    println!("cargo:rustc-env=GLYPH_TARGET={target}");
    // Windows gives the main thread 1 MB, too little for the command tree in
    // debug builds. Use 8 MB like Linux and macOS.
    if target.ends_with("windows-msvc") {
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
    }
}
