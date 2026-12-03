fn main() {
    cc::Build::new()
        .file("src/native.c")
        .std("c11")
        .opt_level(2)
        .debug(true)
        .extra_warnings(true)
        .warnings_into_errors(true)
        .compile("censorguard_native");

    println!("cargo:rerun-if-changed=src/native.c");
    println!("cargo:rustc-link-lib=dylib=bpf");
    println!("cargo:rustc-link-lib=dylib=elf");
    println!("cargo:rustc-link-lib=dylib=z");
}
