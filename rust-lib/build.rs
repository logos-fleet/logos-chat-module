use std::env;
use std::path::PathBuf;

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
    }
}
