{
  description = "Logos Chat Module (native logos-core-nim Rust SDK cdylib)";

  nixConfig = {
    extra-substituters = [ "https://cache.nix.logos.co/public" ];
    extra-trusted-public-keys = [ "public:zaDAOkd+E3cQyFm9J7qejQYd9HoLJc1SJvnk68hNWeI=" ];
  };

  inputs = {
    logos-sdk-common.url = "github:logos-co/logos-sdk-common/515dd92de549d66792483e4f335bb1c69dcc402e";
    logos-sdk-rust = {
      url = "github:logos-fleet/logos-sdk-rust/be9de046836ed1eaeef95ffa3db2845a534982c2";
      inputs.logos-sdk-common.follows = "logos-sdk-common";
    };
    nixpkgs.follows = "logos-sdk-common/nixpkgs";
    rust-overlay.follows = "logos-sdk-rust/rust-overlay";
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      logos-sdk-common,
      logos-sdk-rust,
    }:
    let
      inherit (nixpkgs) lib;
      systems = [
        "aarch64-darwin"
        "x86_64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];
      forAllSystems = f: lib.genAttrs systems f;

      # Phone builds (core-phase plan step 5): nix/mobile.nix.
      mobileFor =
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          };
        in
        import ./nix/mobile.nix {
          inherit system pkgs;
          logosSdkRust = logos-sdk-rust;
          crateSrc = pkgs.runCommand "chat-module-crate-src" { } ''
            mkdir -p $out
            cp -r ${./rust-lib} $out/rust-lib
            cp -r ${logos-sdk-rust} $out/logos-sdk-rust
            chmod -R u+w $out
          '';
          outputHashes = {
                  "account-0.1.0" = "sha256-Jib4BvKDf53ExY7dBFQ5b3wmOFqWa3sFbUECoEZB3Qs=";
                  "chat-proto-0.1.0" = "sha256-us6pALoS4w3vPMMH8l1/Yk7M3MxR2z3KbSEFtDsPEOw=";
                  "de-mls-4.0.0" = "sha256-lguItArORC12PM/wRApkDQjLaaF5y+pyYOv6zJS1eBE=";
                  "sds-0.1.0" = "sha256-GyguZBTRWqnLQ7LK8DmSVrTtgetGxwvkBi28qFtRSz0=";
                };
        };

      perSystem =
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          };
          isDarwin = pkgs.stdenv.hostPlatform.isDarwin;
          ext = if isDarwin then "dylib" else "so";
          libName = "libchat_module.${ext}";

          toolchain = pkgs.rust-bin.stable."1.100.0".minimal;
          rustPlatform = pkgs.makeRustPlatform {
            cargo = toolchain;
            rustc = toolchain;
          };

          lcnCommon = lib.getExe logos-sdk-common.packages.${system}.lcn-common;
          lcnConform = lib.getExe logos-sdk-common.packages.${system}.lcn-conform;
          logosSdkGen = lib.getExe' logos-sdk-rust.packages.${system}.logos-sdk-gen "logos-sdk-gen";
          logosModuleCheck = lib.getExe' logos-sdk-rust.packages.${system}.logos-module-check "logos-module-check";
          logosRustLint = lib.getExe' logos-sdk-rust.packages.${system}.logos-rust-lint "logos-rust-lint";
          descTools = lib.getExe' logos-sdk-rust.packages.${system}.desc-tools "desc_tools";
          metricsSourceCddl = "${logos-sdk-common}/logos_sdk_common/contracts/lcn_metrics_source.cddl";

          # Strip rustc's auto-generated cdylib export list (`*/list`) so the canonical
          # `.exports`/`.map` passed by `build.rs` is the sole export list (prevents
          # transitive `#[no_mangle]` C symbols from SQLCipher/OpenSSL from leaking).
          cdylibLinker = pkgs.writeShellScript "logos-cdylib-cc" ''
            args=()
            prev=
            for a in "$@"; do
              case "$a" in
                -Wl,--version-script=*/list|-Wl,-exported_symbols_list,*/list) ;;
                *)
                  if [[ $prev == -Wl,-exported_symbols_list && $a == -Wl,*/list ]]; then
                    unset 'args[-1]'
                  else
                    args+=("$a")
                  fi
                  ;;
              esac
              prev=$a
            done
            exec ${pkgs.stdenv.cc}/bin/cc "''${args[@]}"
          '';

          # Stage `rust-lib` beside the pinned `logos-sdk-rust` source tree so
          # `logos-sdk = { path = "../logos-sdk-rust/crates/logos-sdk" }` resolves offline.
          crateSrc = pkgs.runCommand "chat-module-crate-src" { } ''
            mkdir -p $out
            cp -r ${./rust-lib} $out/rust-lib
            cp -r ${logos-sdk-rust} $out/logos-sdk-rust
            chmod -R u+w $out
          '';

          crate = rustPlatform.buildRustPackage {
            pname = "chat-module-crate";
            version = "0.4.0";
            src = crateSrc;
            cargoRoot = "rust-lib";
            buildAndTestSubdir = "rust-lib";
            cargoLock = {
              lockFile = ./rust-lib/Cargo.lock;
              outputHashes = {
                "account-0.1.0" = "sha256-Jib4BvKDf53ExY7dBFQ5b3wmOFqWa3sFbUECoEZB3Qs=";
                "chat-proto-0.1.0" = "sha256-us6pALoS4w3vPMMH8l1/Yk7M3MxR2z3KbSEFtDsPEOw=";
                "de-mls-4.0.0" = "sha256-lguItArORC12PM/wRApkDQjLaaF5y+pyYOv6zJS1eBE=";
                "sds-0.1.0" = "sha256-GyguZBTRWqnLQ7LK8DmSVrTtgetGxwvkBi28qFtRSz0=";
              };
            };
            cargoBuildFlags = [ "--lib" ];
            nativeBuildInputs = with pkgs; [
              pkg-config
              perl
              protobuf
              cmake
              python3
              clang
            ];
            dontUseCmakeConfigure = true;
            RUSTFLAGS = "-C linker=${cdylibLinker}";
            checkType = "debug";
            doCheck = true;
            preCheck = ''
              export HOME=$(mktemp -d)
            '';
            installPhase = ''
              runHook preInstall
              mkdir -p $out/lib
              find . -path '*/release/${libName}' -exec cp {} $out/lib/${libName} \;
              test -f $out/lib/${libName}
              runHook postInstall
            '';
          };

          # Verify committed `rust-lib/src/generated/` matches `lcn-common describe` +
          # `logos-sdk-gen render` + `desc_tools schema`, and generate canonical
          # `configuration-declaration.cbor` and empty-map `{}` `conform-config-input.hex`.
          generatedAndConfig = pkgs.runCommand "chat-module-generated-and-config"
            {
              nativeBuildInputs = [ pkgs.python3 ];
            }
            ''
              set -euo pipefail
              mkdir -p $TMPDIR/chat $TMPDIR/delivery $out

              ${lcnCommon} describe \
                --configuration:${./contracts/chat_module_configuration.cddl} \
                --configuration-root:chat.configuration \
                --out:$TMPDIR/chat \
                ${./contracts/chat_module.cddl}
              ${logosSdkGen} render --out $TMPDIR/chat $TMPDIR/chat/chat_module.lcnbd

              for f in chat_module_types.rs chat_module_provider.rs chat_module_client.rs \
                       chat_module_module.rs chat_module.exports chat_module.map; do
                if ! diff -u "$TMPDIR/chat/$f" "${./rust-lib/src/generated}/$f"; then
                  echo "rust-lib/src/generated/$f is out of date" >&2
                  exit 1
                fi
              done
              cmp "$TMPDIR/chat/chat_module.lcnbd" "${./rust-lib/src/generated/chat_module.lcnbd}"

              ${lcnCommon} describe \
                --interface:${metricsSourceCddl} \
                --out:$TMPDIR/delivery \
                ${./contracts/external/delivery_module.cddl}
              ${logosSdkGen} render --out $TMPDIR/delivery $TMPDIR/delivery/delivery_module.lcnbd

              for f in delivery_module_types.rs delivery_module_client.rs; do
                if ! diff -u "$TMPDIR/delivery/$f" "${./rust-lib/src/generated}/$f"; then
                  echo "rust-lib/src/generated/$f is out of date" >&2
                  exit 1
                fi
              done
              cmp "$TMPDIR/delivery/delivery_module.lcnbd" "${./rust-lib/src/generated/delivery_module.lcnbd}"

              # [G1035 (b)] DELIVERY_CONTRACT_ROOT is typed by hand in
              # logos_module.rs; it must be the module root of the delivery_module
              # description regenerated above from the pinned contract.
              python3 - "$TMPDIR/delivery/delivery_module.lcnbd" "${./rust-lib/src/logos_module.rs}" <<'PY'
              import re, sys

              def dec(b, i):
                  ib = b[i]; major = ib >> 5; ai = ib & 31; i += 1
                  if ai < 24: n = ai
                  elif ai == 24: n = b[i]; i += 1
                  elif ai == 25: n = int.from_bytes(b[i:i + 2], "big"); i += 2
                  elif ai == 26: n = int.from_bytes(b[i:i + 4], "big"); i += 4
                  elif ai == 27: n = int.from_bytes(b[i:i + 8], "big"); i += 8
                  else: raise SystemExit("delivery_module.lcnbd: indefinite length")
                  if major == 0: return n, i
                  if major == 1: return -1 - n, i
                  if major == 2: return bytes(b[i:i + n]), i + n
                  if major == 3: return b[i:i + n].decode(), i + n
                  if major == 4:
                      out = []
                      for _ in range(n):
                          v, i = dec(b, i); out.append(v)
                      return out, i
                  if major == 5:
                      out = {}
                      for _ in range(n):
                          k, i = dec(b, i); v, i = dec(b, i); out[k] = v
                      return out, i
                  if major == 6: return dec(b, i)
                  return {20: False, 21: True, 22: None}.get(ai, ai), i

              desc, _ = dec(open(sys.argv[1], "rb").read(), 0)
              roots = [d["root"] for d in desc["documents"] if d.get("role") == "module"]
              if len(roots) != 1:
                  raise SystemExit("delivery_module.lcnbd: expected one module document")
              root = roots[0].hex() if isinstance(roots[0], bytes) else roots[0].lower()

              src = open(sys.argv[2], encoding="utf-8").read()
              m = re.search(r"const DELIVERY_CONTRACT_ROOT: \[u8; 32\] = \[([^\]]*)\];", src)
              if not m:
                  raise SystemExit("DELIVERY_CONTRACT_ROOT not found in rust-lib/src/logos_module.rs")
              typed = bytes(int(x, 16) for x in re.findall(r"0x([0-9a-fA-F]{2})", m.group(1))).hex()
              if typed != root:
                  raise SystemExit(
                      "DELIVERY_CONTRACT_ROOT in rust-lib/src/logos_module.rs is " + typed
                      + ", not the root of the regenerated delivery_module.lcnbd, " + root
                  )
              print("DELIVERY_CONTRACT_ROOT is delivery_module's root " + root)
              PY

              ${descTools} schema "$TMPDIR/delivery/delivery_module.lcnbd" \
                | python3 -c 'import sys; sys.stdout.buffer.write(bytes.fromhex(sys.stdin.read().strip()))' \
                > $TMPDIR/delivery/delivery_module_schema.cbor
              cmp "$TMPDIR/delivery/delivery_module_schema.cbor" "${./rust-lib/src/generated/delivery_module_schema.cbor}"

              # Emit canonical deterministic CBOR `configuration-declaration.cbor` and
              # `conform-config-input.hex` (a loopback registry as the config value) using the
              # exact schema_root and subtree_root rendered into `chat_module_types.rs`.
              python3 - "$TMPDIR/chat/chat_module_types.rs" \
                        "${./contracts/chat_module_configuration.cddl}" \
                        "$out/configuration-declaration.cbor" \
                        "$out/conform-config-input.hex" <<'PY'
              import re, struct, sys

              types_rs = open(sys.argv[1], "r", encoding="utf-8").read()
              cfg_doc = open(sys.argv[2], "r", encoding="utf-8").read()

              m = re.search(
                  r"schema_root:\s*\[([^\]]+)\],\s*subtree_root:\s*\[([^\]]+)\]",
                  types_rs,
              )
              if not m:
                  raise SystemExit("could not locate configuration ROOTS in chat_module_types.rs")
              schema_root = bytes(int(x.strip(), 16) for x in m.group(1).split(","))
              subtree_root = bytes(int(x.strip(), 16) for x in m.group(2).split(","))
              assert len(schema_root) == 32 and len(subtree_root) == 32

              def cbor_head(major: int, n: int) -> bytes:
                  if n < 24:
                      return bytes([(major << 5) | n])
                  if n < 0x100:
                      return bytes([(major << 5) | 24, n])
                  if n < 0x10000:
                      return bytes([(major << 5) | 25]) + struct.pack(">H", n)
                  if n < 0x100000000:
                      return bytes([(major << 5) | 26]) + struct.pack(">I", n)
                  return bytes([(major << 5) | 27]) + struct.pack(">Q", n)

              def cbor_uint(n: int) -> bytes:
                  return cbor_head(0, n)

              def cbor_bytes(b: bytes) -> bytes:
                  return cbor_head(2, len(b)) + b

              def cbor_text(s: str) -> bytes:
                  raw = s.encode("utf-8")
                  return cbor_head(3, len(raw)) + raw

              def cbor_map(entries: list[tuple[str, bytes]]) -> bytes:
                  # RFC 8949 / Logos deterministic CBOR key order: encoded key length then lex.
                  ordered = sorted(entries, key=lambda kv: (len(cbor_text(kv[0])), cbor_text(kv[0])))
                  out = bytearray(cbor_head(5, len(ordered)))
                  for k, v in ordered:
                      out.extend(cbor_text(k))
                      out.extend(v)
                  return bytes(out)

              commitment = cbor_map([
                  ("hash_suite", cbor_text("logos.hash-suite.blake3-256")),
                  ("schema_root", cbor_bytes(schema_root)),
                  ("hash_profile", cbor_text("logos.hash-profile.2026-08.choice-index")),
                  ("commitment_model", cbor_text("logos.commitment-model.2026-10")),
                  ("schema_subtree_root", cbor_bytes(subtree_root)),
              ])

              decl = cbor_map([
                  ("schema", cbor_map([
                      ("root", cbor_text("chat.configuration")),
                      ("document", cbor_text(cfg_doc)),
                      ("schema_commitment", commitment),
                  ])),
              ])
              open(sys.argv[3], "wb").write(decl)

              # [IMPL; G1035] _init always starts chat, and the starter then
              # reaches the contact registry. The conformance run names one on
              # loopback that refuses, so a check publishes nothing to devnet.
              cfg_value = cbor_map([
                  ("contact_registry_url", cbor_text("http://127.0.0.1:9")),
              ])
              cfg_input = cbor_map([
                  ("value", cbor_bytes(cfg_value)),
                  ("value_revision", cbor_uint(1)),
                  ("schema_commitment", commitment),
              ])
              open(sys.argv[4], "w", encoding="utf-8").write(cfg_input.hex())
              PY

              test -s $out/configuration-declaration.cbor
              test -s $out/conform-config-input.hex
            '';

          chat_module = pkgs.stdenv.mkDerivation {
            pname = "chat-module";
            version = "0.4.0";
            dontUnpack = true;
            installPhase = ''
              runHook preInstall
              install -Dm755 ${crate}/lib/${libName} $out/lib/${libName}
            ''
            + lib.optionalString isDarwin ''
              install_name_tool -id $out/lib/${libName} $out/lib/${libName}
            ''
            + ''
              install -Dm644 ${./contracts/chat_module.cddl} $out/chat_module.cddl
              install -Dm644 ${./contracts/chat_module_configuration.cddl} $out/chat_module_configuration.cddl
              install -Dm644 ${./rust-lib/src/generated/chat_module.lcnbd} $out/chat_module.lcnbd
              install -Dm644 ${generatedAndConfig}/configuration-declaration.cbor $out/configuration-declaration.cbor
              install -Dm644 ${./rust-lib/src/generated/chat_module.exports} $out/chat_module.exports
              install -Dm644 ${./rust-lib/src/generated/chat_module.map} $out/chat_module.map
              runHook postInstall
            '';
            meta.description = "chat_module: end-to-end encrypted chat as a native Logos Core Rust SDK cdylib";
          };

          glibcFloor = if pkgs.stdenv.hostPlatform.isLinux then pkgs.glibc.version else null;
          floorFlag = lib.optionalString (glibcFloor != null) "--glibc-floor ${glibcFloor}";

          moduleCheck = pkgs.runCommand "chat-module-binary-check"
            {
              nativeBuildInputs = [ pkgs.python3 ] ++ lib.optional pkgs.stdenv.hostPlatform.isLinux pkgs.binutils;
            }
            ''
              set -euo pipefail
              ${logosModuleCheck} ${chat_module}/lib/${libName} \
                --exports ${chat_module}/chat_module.${if isDarwin then "exports" else "map"} \
                --lang rust --placement process ${floorFlag} 2>&1 | tee $out
            '';

          # [G1035; Fable N1, M1] The init row's item 7 inits four instances in
          # one process, and chat_module runs one at a time (README, Placement).
          # So the row runs in lcn-conform's declared one-instance mode: exactly
          # one of the four inits succeeds, and the report says which mode ran.
          conformCheck = pkgs.runCommand "chat-module-conform" { } ''
            set -euo pipefail
            STATE_DIR=$TMPDIR/state
            mkdir -m 0700 "$STATE_DIR"
            ${lcnConform} check ${chat_module}/lib/${libName} \
              --module:chat_module \
              --one-instance \
              --desc:${chat_module}/chat_module.lcnbd \
              --config:"$(cat ${generatedAndConfig}/conform-config-input.hex)" \
              --state-dir:"$STATE_DIR" 2>&1 | tee $out
          '';

          rustLintCheck = pkgs.runCommand "chat-module-rust-lint" { } ''
            set -euo pipefail
            ${logosRustLint} ${./rust-lib/src} 2>&1 | tee $out
          '';

          # [G1035; Fable's chat-module-aws-lc-hooks ruling, H6] ELF only:
          # rust-lib/link/closed-hooks.sh refuses a library whose dynamic table
          # names any of aws-lc's five allocator hooks, undefined or defined.
          # It runs first over two small libraries the host's linker makes: one
          # that takes the five as aws-lc's mem.c does, refused; the same with
          # rust-lib/link/hidden.c, taken. Then over libchat_module, taken.
          closedHooksCheck = pkgs.runCommandCC "chat-module-closed-hooks" { } ''
            set -euo pipefail
            cat > hooked.c <<'EOF'
            #include <stddef.h>
            extern void sdallocx(void *, size_t, int) __attribute__((weak));
            extern void *OPENSSL_memory_alloc(size_t) __attribute__((weak));
            extern void OPENSSL_memory_free(void *) __attribute__((weak));
            extern size_t OPENSSL_memory_get_size(void *) __attribute__((weak));
            extern void *OPENSSL_memory_realloc(void *, size_t) __attribute__((weak));
            void *planted_alloc(size_t n) { return OPENSSL_memory_alloc ? OPENSSL_memory_alloc(n) : 0; }
            void *planted_realloc(void *p, size_t n) { return OPENSSL_memory_realloc ? OPENSSL_memory_realloc(p, n) : 0; }
            size_t planted_size(void *p) { return OPENSSL_memory_get_size ? OPENSSL_memory_get_size(p) : 0; }
            void planted_free(void *p) { if (OPENSSL_memory_free) OPENSSL_memory_free(p); else if (sdallocx) sdallocx(p, 0, 0); }
            EOF
            echo '{ global: planted_alloc; planted_realloc; planted_size; planted_free; local: *; };' > planted.map
            $CC -O2 -fPIC -c -o hidden.o ${./rust-lib/link/hidden.c}
            $CC -O2 -fPIC -shared -Wl,--version-script=planted.map -o libopen.so hooked.c
            $CC -O2 -fPIC -shared -Wl,--version-script=planted.map -o libclosed.so hooked.c hidden.o
            if bash ${./rust-lib/link/closed-hooks.sh} nm libopen.so 2> refused; then
              echo "a library with the hooks open was not refused" >&2
              exit 1
            fi
            cat refused
            for hook in sdallocx OPENSSL_memory_alloc OPENSSL_memory_free OPENSSL_memory_get_size OPENSSL_memory_realloc; do
              grep -q " $hook\$" refused
            done
            bash ${./rust-lib/link/closed-hooks.sh} nm libclosed.so
            bash ${./rust-lib/link/closed-hooks.sh} nm ${chat_module}/lib/${libName} | tee $out
          '';
        in
        {
          packages = {
            inherit chat_module crate;
            default = chat_module;
          };

          checks = {
            chat-module-generated = generatedAndConfig;
            chat-module-binary-check = moduleCheck;
            chat-module-conform = conformCheck;
            chat-module-rust-lint = rustLintCheck;
          }
          // lib.optionalAttrs pkgs.stdenv.hostPlatform.isElf {
            chat-module-closed-hooks = closedHooksCheck;
          };

          devShells.default = pkgs.mkShell {
            packages = [
              toolchain
              pkgs.pkg-config
              pkgs.perl
              pkgs.protobuf
              pkgs.cmake
              pkgs.python3
              pkgs.clang
            ];
          };
        };

      bySystem = forAllSystems perSystem;
    in
    {
      packages = forAllSystems (s: bySystem.${s}.packages // (mobileFor s).packages or { });
      checks = forAllSystems (s: bySystem.${s}.checks);
      devShells = forAllSystems (s: bySystem.${s}.devShells);
      apps = forAllSystems (s: (mobileFor s).apps or { });
    };
}
