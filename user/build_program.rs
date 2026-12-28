// Building user programs from a build script, so that the program that runs it can embed
// them with `include_bytes!`. Shared by the build scripts of the kernel (the root task), of
// the root task (every other program) and of `check` (its partner) through `include!`,
// since a build-dependency crate in the workspace would be checked for the bare-metal
// target too.

/// Build the programs in `user/programs/<name>`, for each of `names`, in release mode: the
/// paths of their ELFs, in the same order. `user` is the path of the `user/` directory.
///
/// They are built for sap's own target on the architecture that this build is for
/// (`user/<target>.json`). Cargo runs in `user/`, so that user/.cargo/config.toml (core
/// built from source) applies, and without this build's compiler flags, which would
/// override that config.
///
/// One call of cargo builds them all, so that what they share, core first of all, is built
/// once. Each still gets its dependencies with the features that it asks for alone
/// (`feature-unification`): some want `sap-rt` without a heap, and no image depends on
/// which others are built. Their target directory is under this build's output: this
/// build's own is locked while it runs.
///
/// With `SAP_NO_PROGRAMS` set, they aren't built, and the files are empty: for editors,
/// which only check the code that embeds them (.vscode/settings.json).
fn build_user_programs(user: &std::path::Path, names: &[&str]) -> Vec<std::path::PathBuf> {
    // Everything under user/ (the programs, their libraries, the target and its config),
    // the shared ABI and the interface schemas; the workspace manifest, which picks the
    // code generator; and the host crates that build scripts use.
    let sources = [
        ".",
        "../abi",
        "../interfaces",
        "../Cargo.toml",
        "../tools/bindings",
        "../tools/manifests",
        // What to boot, and its requests.
        "../boot",
    ];
    for source in sources {
        println!("cargo:rerun-if-changed={}", user.join(source).display());
    }
    println!("cargo:rerun-if-env-changed=SAP_BOOT");
    println!("cargo:rerun-if-env-changed=SAP_NO_PROGRAMS");

    let target_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("programs");
    if std::env::var_os("SAP_NO_PROGRAMS").is_some() {
        let empty = target_dir.join("empty");
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::write(&empty, []).unwrap();
        return vec![empty; names.len()];
    }

    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let target = match arch.as_str() {
        "arm" => "armv7a-unknown-sap",
        "riscv64" => "riscv64gc-unknown-sap",
        _ => panic!("sap has no target for user programs on {arch}"),
    };
    let status = std::process::Command::new(std::env::var("CARGO").unwrap())
        .current_dir(user)
        .args(["build", "--release", "--target-dir"])
        .arg(&target_dir)
        .arg("--target")
        .arg(user.join(format!("{target}.json")))
        .args(names.iter().map(|name| format!("--package={name}")))
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_BUILD_TARGET")
        .status()
        .unwrap_or_else(|error| panic!("failed to run cargo for {names:?}: {error}"));
    assert!(status.success(), "building {names:?} failed");

    let built = target_dir.join(target).join("release");
    names.iter().map(|name| built.join(name)).collect()
}
