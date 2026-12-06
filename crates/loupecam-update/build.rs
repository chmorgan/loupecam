mod build_version;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build_version.rs");
    println!("cargo:rerun-if-env-changed=LOUPECAM_RELEASE_VERSION");
    println!("cargo:rerun-if-env-changed=PATH");

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let release = std::env::var("LOUPECAM_RELEASE_VERSION").ok();
    if release.is_none() {
        for path in build_version::inputs(&root) {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    let build = build_version::resolve(&root, env!("CARGO_PKG_VERSION"), release.as_deref())
        .expect("could not determine LoupeCam build version");
    if let Some(warning) = build.warning {
        println!("cargo:warning={warning}; using {}", build.version);
    }
    println!("cargo:rustc-env=LOUPECAM_BUILD_VERSION={}", build.version);
    println!("cargo:rustc-env=LOUPECAM_TARGET={}", std::env::var("TARGET").unwrap());
}
