// Building a user program from a build script, so the program that runs it
// can embed the result with `include_bytes!`. Shared by kernel/build.rs (the
// root task) and user/programs/root-task/build.rs (every other program) through
// `include!`, since a build-dependency crate in the workspace would be
// checked for the bare-metal target too.

/// Build the program in `user/programs/<name>` in release mode and return its
/// ELF's path. `user` is the path of the `user/` directory.
///
/// It is built for sap's own target on the architecture that this build is for
/// (`user/<target>.json`). Cargo runs from the program's directory, so
/// user/.cargo/config.toml (core built from source) applies, and without this build's
/// compiler flags, which would override that config. It gets a
/// target directory of its own under this build's output: sharing this
/// build's would deadlock on its lock.
fn build_user_program(user: &std::path::Path, name: &str) -> std::path::PathBuf {
    let target_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join(name);
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let target = match arch.as_str() {
        "arm" => "armv7a-unknown-sap",
        "riscv64" => "riscv64gc-unknown-sap",
        _ => panic!("sap has no target for user programs on {arch}"),
    };
    let status = std::process::Command::new(std::env::var("CARGO").unwrap())
        .current_dir(user.join("programs").join(name))
        .args(["build", "--release", "--target-dir"])
        .arg(&target_dir)
        .arg("--target")
        .arg(user.join(format!("{target}.json")))
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_BUILD_TARGET")
        .status()
        .unwrap_or_else(|e| panic!("failed to run cargo for {name}: {e}"));
    assert!(status.success(), "building {name} failed");
    // Everything under user/ (the program, its libraries, the target and
    // its config), the shared ABI and the interface schemas.
    println!("cargo:rerun-if-changed={}", user.display());
    println!("cargo:rerun-if-changed={}", user.join("../abi").display());
    println!(
        "cargo:rerun-if-changed={}",
        user.join("../interfaces").display()
    );
    // The workspace manifest, which picks the code generator, and the
    // host crates build scripts use.
    println!(
        "cargo:rerun-if-changed={}",
        user.join("../Cargo.toml").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        user.join("../tools/bindings").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        user.join("../tools/manifests").display()
    );
    // What to boot, and its requests.
    println!("cargo:rerun-if-env-changed=SAP_BOOT");
    println!("cargo:rerun-if-changed={}", user.join("../boot").display());
    target_dir.join(target).join("release").join(name)
}
