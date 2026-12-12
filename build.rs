// Generates `include/zimru.h` from the `extern "C"` symbols in `src/cffi/`.
// Runs only when the `cffi` Cargo feature is enabled (see Cargo.toml).

#[cfg(not(feature = "cffi"))]
fn main() {}

#[cfg(feature = "cffi")]
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=cbindgen.toml");
    println!("cargo:rerun-if-changed=src/cffi");

    let crate_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let out_path = std::path::Path::new(&crate_dir)
        .join("include")
        .join("zimru.h");

    let bindings = cbindgen::Builder::new()
        .with_crate(&crate_dir)
        .with_config(cbindgen::Config::from_file("cbindgen.toml").unwrap_or_default())
        .generate()
        .expect("cbindgen failed to generate header");

    let mut rendered = Vec::new();
    bindings.write(&mut rendered);

    let unchanged = std::fs::read(&out_path).is_ok_and(|existing| existing == rendered);
    if !unchanged {
        let wrote_in_tree = std::fs::create_dir_all(out_path.parent().unwrap())
            .and_then(|()| std::fs::write(&out_path, &rendered))
            .is_ok();
        if !wrote_in_tree {
            // Read-only source checkouts (Nix, Bazel, container bind mounts)
            // forbid mutating CARGO_MANIFEST_DIR; emit to OUT_DIR instead.
            if let Ok(out_dir) = std::env::var("OUT_DIR") {
                let fallback = std::path::Path::new(&out_dir).join("zimru.h");
                std::fs::write(fallback, &rendered).expect("write OUT_DIR/zimru.h");
            }
        }
    }
}
