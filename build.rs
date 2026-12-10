fn main() {
    println!("cargo:rerun-if-changed=src/tools/dispatch_read.c");
    // Unoptimized CLI parsing exceeds the default MSVC executable stack
    // reserve. Reserve address space, not eagerly committed physical memory.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
        && std::env::var("PROFILE").as_deref() == Ok("debug") {
        println!("cargo:rustc-link-arg-bin=codex-free=/STACK:8388608");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        cc::Build::new().file("src/tools/dispatch_read.c").flag("-fblocks").compile("codex_free_dispatch_read");
    }
}
