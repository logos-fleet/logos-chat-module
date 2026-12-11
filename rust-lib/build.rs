use std::env;
use std::path::{Path, PathBuf};

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    // Link canonical export list / version script so the cdylib exports only
    // `logos_chat_module_MODULE_*` and `logos_chat_module_CALL_*`.
    if target_os == "macos" || target_os == "ios" {
        let exports = manifest_dir.join("src/generated/chat_module.exports");
        println!("cargo:rerun-if-changed={}", exports.display());
        println!(
            "cargo:rustc-cdylib-link-arg=-Wl,-exported_symbols_list,{}",
            exports.display()
        );
    } else if target_os == "linux" || target_os == "android" {
        let map = manifest_dir.join("src/generated/chat_module.map");
        println!("cargo:rerun-if-changed={}", map.display());
        println!(
            "cargo:rustc-cdylib-link-arg=-Wl,--version-script={}",
            map.display()
        );
        println!("cargo:rustc-cdylib-link-arg=-Wl,-z,defs");
        close_aws_lc_hooks(&manifest_dir);
    }
}

/// [G1035; Fable's chat-module-aws-lc-hooks ruling, H2, H4] On an ELF target,
/// `link/hidden.c` closes aws-lc's five weak allocator hooks (its header says
/// how). `cc` compiles it to an object, and the object itself goes to the
/// cdylib's link: in an archive (`compile()`) it would be skipped in silence,
/// since it defines nothing the link needs. The target (`CARGO_CFG_TARGET_OS`),
/// not the host running this script, picks the branch above.
fn close_aws_lc_hooks(manifest_dir: &Path) {
    let source = manifest_dir.join("link/hidden.c");
    println!("cargo:rerun-if-changed={}", source.display());
    for object in cc::Build::new().file(&source).compile_intermediates() {
        println!("cargo:rustc-link-arg-cdylib={}", object.display());
    }
}
