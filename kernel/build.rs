use std::path::PathBuf;

include!("../user/build_program.rs");

fn main() {
    let dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let own = match arch.as_str() {
        "arm" => "arm",
        "riscv64" => "riscv",
        _ => panic!("the kernel doesn't run on {arch}"),
    };
    let script = dir.join("arch").join(own).join("linker.ld");
    println!("cargo:rustc-link-arg-bins=-T{}", script.display());
    println!("cargo:rerun-if-changed={}", script.display());

    // How often the audit runs, with the `audit` feature: every Nth return
    // to user mode (audit.rs).
    println!("cargo:rerun-if-env-changed=SAP_AUDIT_INTERVAL");
    let interval = std::env::var("SAP_AUDIT_INTERVAL").unwrap_or_else(|_| "1".into());
    println!("cargo:rustc-env=SAP_AUDIT_INTERVAL={interval}");

    // With the audit, how often a preemption check stops without an
    // interrupt (preempt.rs).
    println!("cargo:rerun-if-env-changed=SAP_INJECT_EVERY");
    let inject = std::env::var("SAP_INJECT_EVERY").unwrap_or_else(|_| "7".into());
    println!("cargo:rustc-env=SAP_INJECT_EVERY={inject}");

    // The root task, embedded with `include_bytes!(env!("ROOT_TASK_ELF"))`:
    // `root-task`, or the program `SAP_ROOT` names (`test-kernel`). It is always
    // built in release mode: it is small, and its size is part of the kernel
    // image.
    println!("cargo:rerun-if-env-changed=SAP_ROOT");
    // test-kernel's random operations read it (`random`).
    println!("cargo:rerun-if-env-changed=SAP_SEED");
    let root = std::env::var("SAP_ROOT").unwrap_or_else(|_| "root-task".into());

    // test-kernel sizes some tests down for the audit's ledger.
    if std::env::var_os("CARGO_FEATURE_AUDIT").is_some() {
        // SAFETY: the build script is single-threaded.
        unsafe { std::env::set_var("SAP_KERNEL_AUDIT", "1") };
    }
    let image = build_user_programs(&dir.join("../user"), &[&root]).remove(0);
    println!("cargo:rustc-env=ROOT_TASK_ELF={}", image.display());
}
