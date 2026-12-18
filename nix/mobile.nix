# chat_module on phones (core-phase plan step 5): the same crate, built by logos-sdk-rust's
# `mkLogosRustModule` for Android arm64 (on x86_64 Linux) and iOS (arm64 devices and the arm64
# simulator, with the Mac's Xcode), under the crate's `mobile` profile, which unwinds. Each library
# passes logos-sdk-common's `mobile-audit`. Template: rln_module's nix/mobile.nix.
{
  system,
  pkgs,
  logosSdkRust,
  crateSrc,
  outputHashes,
}:
let
  lib = pkgs.lib;
  generated = ../rust-lib/src/generated;
  # What the crate's build scripts run: OpenSSL's Configure (perl), aws-lc (cmake), prost (protoc).
  buildTools = [ pkgs.perl pkgs.cmake pkgs.protobuf pkgs.pkg-config pkgs.python3 ];
  module =
    target:
    logosSdkRust.lib.mkLogosRustModule {
      inherit system target;
      src = crateSrc;
      pname = "chat-module";
      version = "0.4.0";
      moduleName = "chat_module";
      libName = "chat_module";
      exportsFile = generated + (if lib.hasSuffix "android" target then "/chat_module.map" else "/chat_module.exports");
      cargoLock = {
        lockFile = ../rust-lib/Cargo.lock;
        inherit outputHashes;
      };
      cargoExtraArgs = "--manifest-path rust-lib/Cargo.toml --features mobile";
      profile = "mobile";
      # Android: getrandom 0.3/0.4 without their dlsym fallback (below API 23 only). Not iOS,
      # which has no such backend.
      extraRustflags = lib.optionalString (lib.hasSuffix "android" target)
        ''--cfg getrandom_backend="linux_getrandom"'';
      # iOS: rustls-platform-verifier / keychain reach Security and CoreFoundation.
      allowNeeded = lib.optionals (!lib.hasSuffix "android" target) [
        "/System/Library/Frameworks/Security.framework/Security"
        "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation"
      ];
    };
  # SQLCipher without load_extension: its dlopen/dlsym are refused on a phone (mobile-audit).
  sqliteFlags = "-DSQLITE_OMIT_LOAD_EXTENSION";
  iosTargets = [ "aarch64-apple-ios" "aarch64-apple-ios-sim" ];
in
lib.optionalAttrs (system == "x86_64-linux") {
  packages = lib.mapAttrs' (abi: t: lib.nameValuePair "chat-module-android-${abi}" (
    (module t).overrideAttrs (o: {
      nativeBuildInputs = o.nativeBuildInputs ++ buildTools;
      dontUseCmakeConfigure = true;
      LIBSQLITE3_FLAGS = sqliteFlags;
    })
  )) { arm64 = "aarch64-linux-android"; x86_64 = "x86_64-linux-android"; };
}
// lib.optionalAttrs (system == "aarch64-darwin") {
  apps.build-ios-chat-module = {
    type = "app";
    program = lib.getExe (pkgs.writeShellApplication {
      name = "build-ios-chat-module";
      runtimeInputs = buildTools;
      text = ''
        # Usage: build-ios-chat-module [DIR]   writes DIR/<target>/libchat_module.dylib with its
        # build.log, panic.txt and audit.txt, for each iOS target (default build/ios).
        out=''${1:-build/ios}
        export LIBSQLITE3_FLAGS="${sqliteFlags}"
      '' + lib.concatMapStrings (t: ''
        echo "== ${t}"
        ${lib.getExe (module t)} "$out/${t}"
      '') iosTargets;
    });
  };
}
