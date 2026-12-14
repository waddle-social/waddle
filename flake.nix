{
  description = "Waddle Social monorepo";

  nixConfig = {
    extra-substituters = [ "https://waddle-social.cachix.org" ];
    extra-trusted-public-keys = [
      "waddle-social.cachix.org-1:IN1tU9Pt7QTzvKDfl6Rretgo0rCFC1b/2rSO9JRM9qA="
    ];
  };

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    crane.url = "github:ipetkov/crane";
    rust-overlay.url = "github:oxalica/rust-overlay";
    rust-overlay.inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
      rust-overlay,
    }:
    let
      systems = [
        "aarch64-darwin"
        "x86_64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f system);
      mkPkgs =
        system:
        import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };
      # Registry crates need the patched dependencies' real APIs even
      # when Crane replaces application sources with dependency stubs.
      patchedDependenciesDummyScript = ''
        rm -rf "$out/vendor/minidom"
        cp -R ${./server/vendor/minidom} "$out/vendor/minidom"
        chmod -R u+w "$out/vendor/minidom"
        rm -rf "$out/vendor/kameo"
        cp -R ${./server/vendor/kameo} "$out/vendor/kameo"
        chmod -R u+w "$out/vendor/kameo"
        rm -rf "$out/vendor/prescience"
        cp -R ${./server/vendor/prescience} "$out/vendor/prescience"
        chmod -R u+w "$out/vendor/prescience"
      '';
      # cuengine (a waddle-server dev-dependency) links a cgo archive of its
      # Go bridge. Its build.rs otherwise `go build`s it from source, which
      # downloads Go modules and cannot work in the Nix sandbox; every
      # derivation that rebuilds Rust dependencies failed once the cached
      # ones went stale. Build the archive here from the crate Cargo.lock
      # pins, with vendored modules, and hand it over via CUE_BRIDGE_PATH
      # (build.rs picks up `$CUE_BRIDGE_PATH/release/libcue_bridge.{a,h}`).
      # Bump the version and both hashes with cuengine in server/Cargo.lock.
      mkCueBridge =
        pkgs:
        pkgs.buildGoModule {
          pname = "cuengine-libcue-bridge";
          version = "0.40.6";
          src = pkgs.fetchurl {
            name = "cuengine-0.40.6.tar.gz";
            url = "https://crates.io/api/v1/crates/cuengine/0.40.6/download";
            # server/Cargo.lock checksum for cuengine 0.40.6.
            hash = "sha256-NiBB1SR/dnaX/iny5A+Jb/ZycV+u5gVE3CRA5VC1PAM=";
          };
          vendorHash = "sha256-UD/YJvkzTVVI2gx8LsY8DSKaNIYcDsx+RrtzgryUec8=";
          env.CGO_ENABLED = "1";
          buildPhase = ''
            runHook preBuild
            mkdir -p "$out/release"
            go build -mod=vendor -buildmode=c-archive -o "$out/release/libcue_bridge.a" bridge.go
            runHook postBuild
          '';
          doCheck = false;
          installPhase = ''
            runHook preInstall
            test -f "$out/release/libcue_bridge.h"
            runHook postInstall
          '';
        };
      # Nextest arguments of the all-features test archive. Its member
      # layers compile with exactly these, so Cargo finds their units fresh.
      # Cargo tracks the per-package overrides explicitly for the two largest
      # workspace crates; third-party dependency profiles stay unchanged.
      archiveNextestArgs = ''--cargo-profile "$CARGO_PROFILE" --locked --workspace --all-features --profile ci --lib --tests --config profile.ci-test.package.waddle-server.opt-level=0 --config profile.ci-test.package.waddle-xmpp.opt-level=0 --config profile.ci-test.package.waddle-db.opt-level=0 --config profile.ci-test.package.waddle-permissions.opt-level=0 --config profile.ci-test.package.waddle-s2s.opt-level=0 --config profile.ci-test.package.waddle-sm.opt-level=0'';
      # The default-feature XMPP server lane: `test-support` adds no
      # dependencies; it exposes test fixtures and in-server test seams, so
      # the public suites gated on it run here too (#1777).
      xmppServerNextestArgs = ''--cargo-profile "$CARGO_PROFILE" --locked --package waddle-server --features test-support --profile ci --lib --tests --config profile.ci-test.package.waddle-server.opt-level=0 --config profile.ci-test.package.waddle-xmpp.opt-level=0 --config profile.ci-test.package.waddle-db.opt-level=0 --config profile.ci-test.package.waddle-permissions.opt-level=0 --config profile.ci-test.package.waddle-s2s.opt-level=0 --config profile.ci-test.package.waddle-sm.opt-level=0'';
      # Compile-only layers have stubbed integration targets. The production
      # CI profile's execution filters refer to the real test binaries.
      layerNextest = "cargo nextest run --no-run --config-file ${builtins.toFile "layer-nextest.toml" "[profile.ci]\n"}";
      # Server-relative paths that member layers compile from real sources.
      # waddle-server changes most often (181 of 395 recent Rust commits
      # touched only it) and waddle-xmpp next, so each gets its own layer
      # boundary. Every other path keeps Crane's dependency-only stub.
      memberLayerPaths = rec {
        base = [
          "Cargo.toml"
          ".config/nextest.toml"
          "wit"
          "extensions"
          "crates/waddle-broker"
          "crates/waddle-broker-core"
          "crates/waddle-client-session"
          "crates/waddle-ecdysis"
          "crates/waddle-extensions"
          "crates/waddle-sfu"
          "crates/waddle-tenancy"
          "crates/waddle-ws-test-support"
          "crates/waddle-xmpp-client"
          "crates/waddle-xmpp-client-ffi"
          "crates/waddle-xmpp-client-wasm"
          "crates/waddle-xmpp-core"
        ];
        xmpp = base ++ [ "crates/waddle-xmpp" ];
        domain = xmpp ++ [
          "crates/waddle-db"
          "crates/waddle-permissions"
          "crates/waddle-s2s"
          "crates/waddle-sm"
        ];
      };
      # Exact non-dev Cargo path-dependency closure of waddle-server, used for
      # release binary member layers so client/extension/test edits never
      # invalidate release intermediate crates.
      serverReleaseLayerPaths = rec {
        base = [
          "Cargo.toml"
          "wit"
          "crates/waddle-broker"
          "crates/waddle-broker-core"
          "crates/waddle-ecdysis"
          "crates/waddle-extensions"
          "crates/waddle-sfu"
          "crates/waddle-tenancy"
          "crates/waddle-xmpp-core"
        ];
        xmpp = base ++ [ "crates/waddle-xmpp" ];
        domain = xmpp ++ [
          "crates/waddle-db"
          "crates/waddle-permissions"
          "crates/waddle-s2s"
          "crates/waddle-sm"
        ];
      };
      realMemberPath =
        lib:
        { excludeTests ? false }:
        rel:
        let
          fullPath = ./server + "/${rel}";
          manifestPath = fullPath + "/Cargo.toml";
          hasExplicitTestTarget =
            builtins.pathExists manifestPath
            && lib.hasInfix "[[test]]" (builtins.readFile manifestPath);
          hasTestsDir =
            excludeTests
            && builtins.pathExists (fullPath + "/tests")
            && !hasExplicitTestTarget;
          source =
            if hasTestsDir then
              lib.fileset.toSource {
                root = fullPath;
                fileset = lib.fileset.difference fullPath (fullPath + "/tests");
              }
            else
              builtins.path {
                path = fullPath;
                name = "waddle-member-${lib.strings.sanitizeDerivationName rel}";
              };
        in
        ''
          rm -rf "$out/${rel}"
          mkdir -p "$(dirname "$out/${rel}")"
          cp -R ${source} "$out/${rel}"
          chmod -R u+w "$out/${rel}"
        '';
      # Fail evaluation when a workspace member or first-party path
      # dependency is in no member layer: the layers would stub it, every
      # lane would recompile it, and the test archive's reuse guard would
      # fail with a misleading fingerprint message.
      memberLayerCoverage =
        lib:
        let
          covered = memberLayerPaths.domain ++ [ "crates/waddle-server" ];
          isCovered = path: lib.any (prefix: path == prefix || lib.hasPrefix "${prefix}/" path) covered;
          normalize =
            path:
            lib.concatStringsSep "/" (
              lib.foldl' (
                parts: part:
                if part == "." || part == "" then
                  parts
                else if part == ".." then
                  lib.init parts
                else
                  parts ++ [ part ]
              ) [ ] (lib.splitString "/" path)
            );
          manifest = dir: builtins.fromTOML (builtins.readFile (./server + "/${dir}/Cargo.toml"));
          dependencyTables =
            toml:
            lib.concatMap (table: lib.attrValues (toml.${table} or { })) [
              "dependencies"
              "dev-dependencies"
              "build-dependencies"
            ]
            ++ lib.concatMap (
              target:
              lib.concatMap (table: lib.attrValues (target.${table} or { })) [
                "dependencies"
                "dev-dependencies"
                "build-dependencies"
              ]
            ) (lib.attrValues (toml.target or { }));
          pathDependencies =
            dir:
            map (dependency: normalize "${dir}/${dependency.path}") (
              lib.filter (dependency: builtins.isAttrs dependency && dependency ? path) (
                dependencyTables (manifest dir)
              )
            );
          members = (manifest ".").workspace.members;
          required = lib.filter (path: !(lib.hasPrefix "vendor/" path)) (
            lib.unique (members ++ lib.concatMap pathDependencies members)
          );
          missing = lib.filter (path: !(isCovered path)) required;
        in
        lib.assertMsg (missing == [ ])
          "flake.nix memberLayerPaths is missing ${lib.concatStringsSep ", " missing}; add each to a member layer (base, xmpp, or domain).";
      releaseMemberLayerCoverage =
        lib:
        let
          covered = serverReleaseLayerPaths.domain ++ [ "crates/waddle-server" ];
          isCovered = path: lib.any (prefix: path == prefix || lib.hasPrefix "${prefix}/" path) covered;
          normalize =
            path:
            lib.concatStringsSep "/" (
              lib.foldl' (
                parts: part:
                if part == "." || part == "" then
                  parts
                else if part == ".." then
                  lib.init parts
                else
                  parts ++ [ part ]
              ) [ ] (lib.splitString "/" path)
            );
          manifest = dir: builtins.fromTOML (builtins.readFile (./server + "/${dir}/Cargo.toml"));
          nonDevDependencyTables =
            toml:
            lib.concatMap (table: lib.attrValues (toml.${table} or { })) [
              "dependencies"
              "build-dependencies"
            ]
            ++ lib.concatMap (
              target:
              lib.concatMap (table: lib.attrValues (target.${table} or { })) [
                "dependencies"
                "build-dependencies"
              ]
            ) (lib.attrValues (toml.target or { }));
          pathDependencies =
            dir:
            map (dependency: normalize "${dir}/${dependency.path}") (
              lib.filter (dependency: builtins.isAttrs dependency && dependency ? path) (
                nonDevDependencyTables (manifest dir)
              )
            );
          closure = lib.genericClosure {
            startSet = [ { key = "crates/waddle-server"; } ];
            operator =
              item:
              map (dep: { key = dep; }) (
                lib.filter (p: !(lib.hasPrefix "vendor/" p)) (pathDependencies item.key)
              );
          };
          required = lib.filter (path: path != "crates/waddle-server") (map (item: item.key) closure);
          missing = lib.filter (path: !(isCovered path)) required;
        in
        lib.assertMsg (missing == [ ])
          "flake.nix serverReleaseLayerPaths is missing ${lib.concatStringsSep ", " missing}; add each to serverReleaseLayerPaths (base, xmpp, or domain).";
      # Crane builds third-party dependencies once, but a lane that consumes
      # only that artifact recompiles all workspace members whenever any
      # source file changes. Member layers sit between the two: a layer is
      # the lane's own compile command run over Crane's dependency stub
      # source, with the listed members restored to their real files. Each
      # real path is a separate store path, so editing waddle-server leaves
      # both layers' derivations unchanged and a lane compiles only
      # waddle-server on top of them.
      #
      # Cargo decides freshness by fingerprint and source mtime. Nix gives
      # every source file the same mtime, so reuse is only sound because a
      # layer's inputs contain every file its real members compile from: a
      # member reading a file outside these paths fails to build in the
      # layer rather than reusing stale output. Stubbed members carry
      # Crane's store-path build script, so their stub units never match
      # the real crates and are always rebuilt by the consumer.
      #
      # `args` and `buildPhaseCargoCommand` must match the consuming lane's
      # environment and compile command exactly; any difference changes
      # Cargo fingerprints and silently turns the layers into extra work.
      mkMemberLayers =
        {
          craneLib,
          lib,
          pname,
          args,
          cargoArtifacts,
          buildPhaseCargoCommand,
          basePaths ? memberLayerPaths.base,
          xmppPaths ? memberLayerPaths.xmpp,
          domainPaths ? memberLayerPaths.domain,
          excludeTests ? false,
          includeXmppLayer ? true,
          includeDomainLayer ? includeXmppLayer,
          checkCoverage ? true,
          stripPostUnpack ? true,
        }:
        let
          realPath = realMemberPath lib { inherit excludeTests; };
          cleanedArgs = builtins.removeAttrs args (
            [
              "cargoArtifacts"
              "cargoExtraArgs"
              "cargoBuildExtraArgs"
              "cargoCheckExtraArgs"
              "cargoTestExtraArgs"
            ]
            ++ lib.optionals stripPostUnpack [ "postUnpack" ]
          );
          mkLayer =
            name: paths: previous:
            craneLib.mkCargoDerivation (
              cleanedArgs
              // {
                pname = "${pname}-${name}";
                src = craneLib.mkDummySrc {
                  inherit (args) src;
                  extraDummyScript = patchedDependenciesDummyScript + lib.concatMapStrings realPath paths;
                };
                # Vendor from the real source, as buildDepsOnly does, so
                # evaluation never reads the stub source derivation.
                cargoVendorDir = craneLib.vendorCargoDeps { inherit (args) src; };
                cargoArtifacts = previous;
                inherit buildPhaseCargoCommand;
                doCheck = false;
                doInstallCargoArtifacts = true;
              }
            );
          base = mkLayer "members-base" basePaths cargoArtifacts;
          xmpp = if includeXmppLayer then mkLayer "members-xmpp" xmppPaths base else base;
        in
        assert !checkCoverage || memberLayerCoverage lib;
        if includeDomainLayer then mkLayer "members-domain" domainPaths xmpp else xmpp;
      mkTestRustcWrapper =
        pkgs:
        pkgs.writeShellScript "waddle-test-archive-rustc" ''
          # Keep Nix's linker wrapper, including its runtime library paths.
          export PATH="${pkgs.lib.makeBinPath [ pkgs.mold ]}:$PATH"
          exec "$@" -C linker-features=-lld -C link-arg=-fuse-ld=mold
        '';
      # Waddle for Linux (apps/linux): the GTK4 + libadwaita client, built as
      # `packages.<system>.linux` so `nix build .#linux` and `nix run .#linux`
      # work. It is its own Cargo workspace and reaches the shared client
      # crates in server/ by path, so the source is those crates plus the app.
      # fontconfig configuration that adds the Polar Huddle fonts
      # (apps/linux/data/fonts) to the system's, for FONTCONFIG_FILE.
      waddleFontsConf =
        pkgs:
        pkgs.makeFontsConf {
          fontDirectories = [ ./apps/linux/data/fonts ];
        };
      mkWaddleLinux =
        pkgs:
        let
          lib = pkgs.lib;
          toolchain = pkgs.rust-bin.fromRustupToolchainFile ./apps/linux/rust-toolchain.toml;
          # libwebrtc is built against Chromium's libc++, and its C++ bridges
          # need clang 21 or later. Setting CXX alone is not enough: stdenv's
          # cc-wrapper hook re-exports CXX=g++ at build time, so the whole
          # derivation uses the clang 21 stdenv.
          craneLib = ((crane.mkLib pkgs).overrideToolchain toolchain).overrideScope (
            _final: _prev: { stdenvSelector = p: p.llvmPackages_21.stdenv; }
          );
          # The livekit crate's build script would download this prebuilt
          # libwebrtc archive, which the sandbox forbids; LK_CUSTOM_WEBRTC
          # points it at the unpacked copy instead. The tag is the
          # WEBRTC_TAG of the locked webrtc-sys-build, so bump the tag and
          # both hashes together whenever `cargo update` moves webrtc-sys.
          webrtcTag = "webrtc-a6e4448";
          webrtcArchive =
            {
              "x86_64-linux" = {
                triple = "linux-x64-release";
                hash = "sha256-8TK1dE3Fs9Ckpc9eBrgzGgpx/JVec5AcrLnwygJwMfo=";
              };
              "aarch64-linux" = {
                triple = "linux-arm64-release";
                hash = "sha256-pk0vFOEl5RzreoVVJ0Ad8NP84hdyxn4q75Wv/wyuvfM=";
              };
            }
            .${pkgs.stdenv.hostPlatform.system};
          webrtc =
            pkgs.runCommand "livekit-libwebrtc-${webrtcTag}-${webrtcArchive.triple}"
              {
                nativeBuildInputs = [ pkgs.unzip ];
                src = pkgs.fetchurl {
                  url = "https://github.com/livekit/rust-sdks/releases/download/${webrtcTag}/webrtc-${webrtcArchive.triple}.zip";
                  inherit (webrtcArchive) hash;
                };
              }
              ''
                unzip -q "$src" -d "$TMPDIR/unpacked"
                mv "$TMPDIR/unpacked/${webrtcArchive.triple}" "$out"
              '';
          # libwebrtc opens PulseAudio and ALSA at run time, and loads the
          # screen-capture libraries lazily.
          runtimeLibs = [
            pkgs.libpulseaudio
            pkgs.alsa-lib
            pkgs.libdrm
            pkgs.libgbm
            pkgs.libx11
            pkgs.libxfixes
            pkgs.libxdamage
            pkgs.libxrandr
            pkgs.libxcomposite
            pkgs.libxext
          ];
        in
        craneLib.buildPackage {
          pname = "waddle-linux";
          version = "0.1.0";
          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./apps/linux
              ./server/Cargo.toml
              ./server/crates
            ];
          };
          cargoLock = ./apps/linux/Cargo.lock;
          cargoToml = ./apps/linux/Cargo.toml;
          postUnpack = ''
            cd "$sourceRoot/apps/linux"
            sourceRoot="$PWD"
          '';
          strictDeps = true;
          doCheck = false;
          # No dependency-only derivation: the path dependencies outside the
          # app's own directory do not survive Crane's source stubbing.
          cargoArtifacts = null;
          nativeBuildInputs = [
            pkgs.pkg-config
            pkgs.blueprint-compiler
            pkgs.wrapGAppsHook4
          ];
          buildInputs = [
            pkgs.gtk4
            pkgs.libadwaita
            pkgs.gdk-pixbuf
            pkgs.glib
          ]
          ++ runtimeLibs;
          env.LK_CUSTOM_WEBRTC = "${webrtc}";
          # The Polar Huddle fonts (SIL OFL): GTK has no @font-face, so the
          # wrapper points fontconfig at a config that adds them to the
          # system's. `--set-default` leaves a user's own FONTCONFIG_FILE be.
          preFixup = ''
            gappsWrapperArgs+=(--prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath runtimeLibs})
            gappsWrapperArgs+=(--set-default FONTCONFIG_FILE ${waddleFontsConf pkgs})
          '';
          postInstall = ''
            install -Dm644 data/social.waddle.Waddle.desktop \
              "$out/share/applications/social.waddle.Waddle.desktop"
            install -Dm644 data/social.waddle.Waddle.metainfo.xml \
              "$out/share/metainfo/social.waddle.Waddle.metainfo.xml"
            install -Dm644 data/icons/hicolor/scalable/apps/social.waddle.Waddle.svg \
              "$out/share/icons/hicolor/scalable/apps/social.waddle.Waddle.svg"
            install -Dm644 -t "$out/share/icons/hicolor/symbolic/actions" \
              data/icons/hicolor/symbolic/actions/*.svg
            install -Dm644 -t "$out/share/fonts/truetype/waddle" data/fonts/*.ttf
          '';
          meta = {
            description = "Waddle for Linux: a GTK4 + libadwaita client";
            license = lib.licenses.agpl3Plus;
            mainProgram = "waddle-linux";
            platforms = [
              "x86_64-linux"
              "aarch64-linux"
            ];
          };
        };
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = mkPkgs system;
          lib = pkgs.lib;
          rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./server/rust-toolchain.toml;
          craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;
          testArchiveRustc = mkTestRustcWrapper pkgs;
          # Runner shapes for the co-located shard lane. CI gates only on the
          # production lane. The others exist for ci/runner-benchmark, which
          # measures whether a smaller Namespace machine, or more Cargo jobs
          # on the same one, serves the lane as well; they are never gates.
          productionShardLane = {
            shardCores = 4;
            cargoBuildJobs = 4;
            minMemoryGiB = 28;
          };
          benchmarkShardLanes = {
            # Keep an explicit 32x64 baseline entry under a benchmark name so
            # runner benchmarks remain comparable with the production 16x32 lane.
            "32x64" = {
              shardCores = 8;
              cargoBuildJobs = 4;
              minMemoryGiB = 56;
            };
            "16x32" = productionShardLane;
            "16x32-j8" = {
              shardCores = 4;
              cargoBuildJobs = 8;
              minMemoryGiB = 28;
            };
            "8x32" = {
              shardCores = 2;
              cargoBuildJobs = 4;
              minMemoryGiB = 28;
            };
            "32x64-j16" = {
              shardCores = 8;
              cargoBuildJobs = 16;
              minMemoryGiB = 56;
            };
          };
          mkTestBuilderMemoryGuard = minMemoryGiB: ''
            # MemTotal can exceed a container's cgroup limit. Enforce
            # both when cgroup v2 exposes its memory limit. Allow for
            # kernel reservations: 28 GiB on a nominal 32 GB runner.
            required_memory_kib=$((${toString minMemoryGiB} * 1024 * 1024))
            available_memory_kib=$(awk '/^MemTotal:/ { print $2 }' /proc/meminfo)
            if [ -r /sys/fs/cgroup/memory.max ]; then
              cgroup_memory_bytes=$(cat /sys/fs/cgroup/memory.max)
              if [ "$cgroup_memory_bytes" != max ]; then
                cgroup_memory_kib=$((cgroup_memory_bytes / 1024))
                if [ "$cgroup_memory_kib" -lt "$available_memory_kib" ]; then
                  available_memory_kib=$cgroup_memory_kib
                fi
              fi
            fi
            if [ "$available_memory_kib" -lt "$required_memory_kib" ]; then
              echo "waddle-server-test-archive requires ${toString minMemoryGiB} GiB of builder memory; use waddle-server-test on smaller machines" >&2
              exit 1
            fi
          '';
          # Opt in to a 32 GB builder; the ordinary check keeps one Cargo job.
          # Build portable archives once. Four isolated Nix sandboxes run
          # them on disjoint four-CPU sets on the same 16-core builder.
          mkServerTestArchive = lane: self.checks.${system}.waddle-server-test.overrideAttrs (old: let
            # Production reuses the member layers and compiles only
            # waddle-server when that is all that changed. Benchmark lanes
            # keep compiling every member, so their timings stay comparable.
            useMemberLayers = (lane.benchmarkName or "") == "";
          in {
            pname = "waddle-server-test-archive";
            cargoArtifacts =
              if useMemberLayers then
                self.checks.${system}.waddle-server-test-archive-members
              else
                old.cargoArtifacts;
            outputs = [
              "out"
              "shard1"
              "shard2"
              "shard3"
              "shard4"
            ];
            CARGO_BUILD_JOBS = toString lane.cargoBuildJobs;
            # Empty for production. Lanes with equal settings still get their
            # own archive derivation, so each benchmark variant compiles.
            waddleBenchmarkLane = lane.benchmarkName or "";
            doInstallCargoArtifacts = false;
            # Metadata lives in out; it contains no runtime libraries. Avoid
            # stdenv adding out/lib to every shard's executable RPATH.
            NIX_NO_SELF_RPATH = "1";
            # Compilation and test listing do not require a live database.
            preCheck = "";
            checkPhase = ''
              ${mkTestBuilderMemoryGuard lane.minMemoryGiB}
              runHook preCheck
              ${lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
                # Cargo fingerprints this wrapper for workspace members only;
                # cached third-party dependencies retain their existing flags.
                export RUSTC_WORKSPACE_WRAPPER=${testArchiveRustc}
                echo "WADDLE_CI_METRIC phase=compile linker=mold version=${pkgs.mold.version}"
              ''}
              mkdir -p "$out/ci-performance"
              # Every build/list/archive call shares the member layers' arguments.
              nextest_args=(${archiveNextestArgs})
              echo "WADDLE_CI_METRIC phase=compile waddle_server_opt_level=0 waddle_xmpp_opt_level=0 dependency_profile_unchanged=true"
              ${pkgs.time}/bin/time -f 'WADDLE_CI_METRIC phase=compile elapsed_seconds=%e user_seconds=%U system_seconds=%S cpu=%P max_process_rss_kib=%M exit_code=%x' \
                  cargo nextest run "''${nextest_args[@]}" --no-run --timings \
                    --cargo-message-format json-render-diagnostics > "$TMPDIR/compile-messages.jsonl"
                ${pkgs.python3}/bin/python3 ${./server/scripts/check_member_layer_reuse.py} \
                  "$TMPDIR/compile-messages.jsonl" --root "$PWD" \
                  ${lib.optionalString (!useMemberLayers) "--report-only"} \
                  --rebuild-allowed crates/waddle-server
                # This is the visible cgroup's lifetime peak, which can
                # include dependency preparation; it is not a phase RSS.
                if [ -r /sys/fs/cgroup/memory.peak ]; then
                  echo "WADDLE_CI_METRIC phase=compile cgroup_lifetime_peak_bytes=$(cat /sys/fs/cgroup/memory.peak)"
                fi
                if [ -r /sys/fs/cgroup/memory.events ]; then
                  while read -r event count; do
                    echo "WADDLE_CI_METRIC phase=compile cgroup_lifetime_memory_event=$event count=$count"
                  done < /sys/fs/cgroup/memory.events
                fi
              cp "''${CARGO_TARGET_DIR:-target}/cargo-timings/cargo-timing.html" "$out/ci-performance/cargo-timing.html"
              cargo nextest list "''${nextest_args[@]}" --message-format json > "$out/test-inventory.json"
              ${pkgs.python3}/bin/python3 ${./server/scripts/plan_nextest_binary_shards.py} \
                "$out/test-inventory.json" "$out" --count 4 \
                --shared-binary waddle-server --shared-binary waddle-server::it
              archive_outputs=("$shard1" "$shard2" "$shard3" "$shard4")
              coverage_inventories=()
              set -o pipefail
              for partition in 1 2 3 4; do
                archive_output="''${archive_outputs[$((partition - 1))]}"
                mkdir -p "$archive_output"
                filter=$(cat "$out/partition-$partition.filter")
                cargo nextest list "''${nextest_args[@]}" -E "$filter" \
                  --message-format json > "$out/partition-$partition.json"
                cp "$out/partition-$partition.whole.filter" "$archive_output/whole.filter"
                cp "$out/shared.filter" "$archive_output/shared.filter"
                cargo nextest list "''${nextest_args[@]}" -E "$(cat "$archive_output/whole.filter")" \
                  --message-format json > "$out/whole-$partition.json"
                cargo nextest list "''${nextest_args[@]}" -E "$(cat "$archive_output/shared.filter")" \
                  --partition "hash:$partition/4" --message-format json > "$out/shared-$partition.json"
                # Comparison metadata contains compiler/vendor paths, not
                # runtime roots. Preserve its full contents compressed; ELF
                # runtime dependencies remain explicit below.
                ${pkgs.gzip}/bin/gzip -n -c "$out/whole-$partition.json" > "$archive_output/whole-inventory.json.gz"
                ${pkgs.gzip}/bin/gzip -n -c "$out/shared-$partition.json" > "$archive_output/shared-inventory.json.gz"
                coverage_inventories+=("$out/whole-$partition.json" "$out/shared-$partition.json")
              done
              ${pkgs.python3}/bin/python3 ${./server/scripts/check_nextest_shards.py} \
                "$out/test-inventory.json" "''${coverage_inventories[@]}" --count 8 \
                --shared-binary waddle-server --shared-binary waddle-server::it \
                > "$out/partition-coverage.json"
              # Cargo inventory creation has finished before packaging starts.
              # Each job writes only its own output. Cargo's build lock still
              # serializes its brief freshness check; compression, ELF checks
              # and content hashing can use the otherwise idle builder cores.
              package_archive() (
                set -euo pipefail
                partition="$1"
                archive_output="''${archive_outputs[$((partition - 1))]}"
                filter=$(cat "$out/partition-$partition.filter")
                ${pkgs.time}/bin/time -f "WADDLE_CI_METRIC phase=archive shard=$partition elapsed_seconds=%e user_seconds=%U system_seconds=%S cpu=%P max_process_rss_kib=%M exit_code=%x" \
                  cargo nextest archive "''${nextest_args[@]}" -E "$filter" \
                    --archive-format tar-zst --archive-file "$archive_output/archive.tar.zst"
                # Mirror nextest's native binary filtering when retaining Nix
                # runtime roots: selected test binaries and their packages'
                # executable helpers. Compressed ELFs hide these references.
                ${pkgs.jq}/bin/jq -r --arg target "''${CARGO_TARGET_DIR:-target}" '
                  . as $inventory |
                  [.["rust-suites"][] | select(.status == "listed")] as $suites |
                  ($suites[] | .["binary-path"]),
                  ($suites | map(.["package-id"]) | unique[] as $package |
                    $inventory["rust-build-meta"]["non-test-binaries"][$package][]? |
                    select(.kind == "bin-exe") | $target + "/" + .path)
                ' "$out/partition-$partition.json" | sort -u | while IFS= read -r binary; do
                  # Read headers and linker identity without loading whole ELFs.
                  binary_metadata=$(${pkgs.binutils}/bin/readelf --wide --program-headers --dynamic --string-dump=.comment "$binary")
                  ${lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
                    if ! grep -Eq '] +mold ${lib.escapeRegex pkgs.mold.version}( |$)' <<< "$binary_metadata"; then
                      echo "Expected mold ${pkgs.mold.version} in archived binary: $binary" >&2
                      exit 1
                    fi
                    echo "WADDLE_CI_METRIC phase=linker_verified linker=mold shard=$partition binary=$binary" >&2
                  ''}
                  printf '%s\n' "$binary_metadata" |
                    awk '/Requesting program interpreter:/ || /\((RPATH|RUNPATH)\)/ {
                      sub(/\][[:space:]]*$/, "")
                      print
                    }'
                done | grep -Eo '/nix/store/[a-z0-9]{32}-[^/:[:space:]]+' | sort -u > "$archive_output/runtime-references"
                # Bind the exact bytes consumed by each worker, regardless of
                # whether they arrive through a binary cache or raw artifact.
                content_hash_started=$SECONDS
                (cd "$archive_output" && ${pkgs.coreutils}/bin/sha256sum \
                  archive.tar.zst whole.filter shared.filter \
                  whole-inventory.json.gz shared-inventory.json.gz runtime-references) \
                  > "$archive_output/archive-content-checksums"
                echo "WADDLE_CI_METRIC phase=archive_content_hash shard=$partition elapsed_seconds=$((SECONDS - content_hash_started))"
                wc -c "$archive_output/archive.tar.zst"
              )
              package_started=$SECONDS
              package_pids=()
              for partition in 1 2 3 4; do
                package_archive "$partition" &
                package_pids+=("$!")
              done
              package_status=0
              for package_pid in "''${package_pids[@]}"; do
                if wait "$package_pid"; then
                  :
                else
                  package_status=1
                fi
              done
              if [[ "$package_status" -ne 0 ]]; then
                echo "At least one test archive failed to package or verify" >&2
                exit "$package_status"
              fi
              echo "WADDLE_CI_METRIC phase=archive_all elapsed_seconds=$((SECONDS - package_started)) concurrency=4"
              runHook postCheck
            '';
          });
          serverTestArchive = mkServerTestArchive productionShardLane;
          mkServerTestShardFor =
            lane: partition:
            let
              testCheck = self.checks.${system}.waddle-server-test;
              archiveOutput = (mkServerTestArchive lane).${"shard${toString partition}"};
            in
            pkgs.stdenvNoCC.mkDerivation (
              {
                # Execute compiled archives without inheriting Crane compiler,
                # vendoring hooks, or development outputs. Retain test fixtures
                # and the exact database/environment setup from the full lane.
                inherit (testCheck)
                  version
                  src
                  strictDeps
                  postUnpack
                  preBuild
                  SSL_CERT_FILE
                  WADDLE_CERTS_EPHEMERAL
                  WADDLE_TEST_FIXED_ACCOUNT_ENABLED
                  WADDLE_TEST_FIXED_ACCOUNT_PASSWORD
                  WADDLE_UPLOAD_DIR
                  RUST_BACKTRACE
                  RUST_MIN_STACK
                  ;
                preCheck = testCheck.preCheck or "";
              pname = "waddle-server-test-shard-${toString partition}";
              dontConfigure = true;
              doCheck = true;
              buildPhase = ''
                runHook preBuild
                runHook postBuild
              '';
              installPhase = ''mkdir -p "$out"'';
              checkPhase = ''
                ${pkgs.python3}/bin/python3 ${./server/scripts/pin-nextest-shard.py} \
                  --parent-pid "$$" --partition ${toString partition} --count 4 --cores ${toString lane.shardCores}
                runHook preCheck
                mkdir -p "$out"
                extracted="$TMPDIR/nextest-archive"
                mkdir -p "$extracted"
                whole_filter=$(cat ${archiveOutput}/whole.filter)
                shared_filter=$(cat ${archiveOutput}/shared.filter)
                # Nextest sets runtime manifest/binary paths after remapping.
                # Nix uses different temporary source roots on each worker.
                ${pkgs.cargo-nextest}/bin/cargo-nextest nextest list --profile ci --archive-file ${archiveOutput}/archive.tar.zst \
                  --extract-to "$extracted" --workspace-remap "$PWD" \
                  -E "$whole_filter" --message-format json > "$out/whole-inventory.json"
                ${pkgs.python3}/bin/python3 ${./server/scripts/check_nextest_shards.py} --compare-partition \
                  ${archiveOutput}/whole-inventory.json.gz "$out/whole-inventory.json" \
                  > "$out/whole-coverage.json"
                # Both phases reuse one extraction. The two slow binaries are
                # shared across workers, with disjoint per-test partitions.
                reused_args=(--profile ci
                  --cargo-metadata "$extracted/target/nextest/cargo-metadata.json"
                  --binaries-metadata "$extracted/target/nextest/binaries-metadata.json"
                  --target-dir-remap "$extracted/target" --build-dir-remap "$extracted/target"
                  --workspace-remap "$PWD")
                ${pkgs.cargo-nextest}/bin/cargo-nextest nextest list "''${reused_args[@]}" -E "$shared_filter" \
                  --partition "hash:${toString partition}/4" --message-format json > "$out/shared-inventory.json"
                ${pkgs.python3}/bin/python3 ${./server/scripts/check_nextest_shards.py} --compare-partition \
                  ${archiveOutput}/shared-inventory.json.gz "$out/shared-inventory.json" \
                  > "$out/shared-coverage.json"
                # Keep each run's JUnit report (the `ci` profile writes it to
                # the remapped workspace's target/nextest/ci): the lane checks
                # executed test names against required-cluster-tests.txt.
                take_junit_report() {
                  local roots=("$PWD" "$extracted")
                  if [ -n "''${CARGO_TARGET_DIR:-}" ] && [ -d "$CARGO_TARGET_DIR" ]; then
                    roots+=("$CARGO_TARGET_DIR")
                  fi
                  local reports
                  mapfile -t reports < <(find "''${roots[@]}" -path '*/nextest/ci/junit.xml' -type f | sort -u)
                  if [ "''${#reports[@]}" -ne 1 ]; then
                    echo "expected exactly one nextest JUnit report, found ''${#reports[@]}: ''${reports[*]}" >&2
                    return 1
                  fi
                  mv "''${reports[0]}" "$out/$1"
                }
                ${pkgs.time}/bin/time -f 'WADDLE_CI_METRIC phase=tests shard=${toString partition} selection=whole elapsed_seconds=%e user_seconds=%U system_seconds=%S cpu=%P max_process_rss_kib=%M exit_code=%x' \
                  ${pkgs.cargo-nextest}/bin/cargo-nextest nextest run "''${reused_args[@]}" --test-threads ${toString lane.shardCores} -E "$whole_filter"
                take_junit_report junit-whole.xml
                ${pkgs.time}/bin/time -f 'WADDLE_CI_METRIC phase=tests shard=${toString partition} selection=shared elapsed_seconds=%e user_seconds=%U system_seconds=%S cpu=%P max_process_rss_kib=%M exit_code=%x' \
                  ${pkgs.cargo-nextest}/bin/cargo-nextest nextest run "''${reused_args[@]}" --test-threads ${toString lane.shardCores} -E "$shared_filter" --partition "hash:${toString partition}/4"
                take_junit_report junit-shared.xml
                runHook postCheck
              '';
              }
              // lib.optionalAttrs (testCheck ? NEXTEST_SHOW_PROGRESS) {
                inherit (testCheck) NEXTEST_SHOW_PROGRESS;
              }
            );
          mkServerTestShard = mkServerTestShardFor productionShardLane;
          serverPackageSrc = lib.fileset.toSource {
            root = ./server;
            fileset =
              let
                testFiles = lib.fileset.unions [
                  ./server/crates/waddle-server/tests
                  ./server/crates/waddle-permissions/tests
                  ./server/crates/waddle-s2s/tests
                  ./server/crates/waddle-sm/tests
                  ./server/crates/waddle-xmpp/tests
                ];
              in
              lib.fileset.unions [
                ./server/Cargo.toml
                ./server/Cargo.lock
                (lib.fileset.difference ./server/crates testFiles)
                ./server/extensions
                ./server/vendor
                ./server/wit
              ];
          };
          serverCheckSrc = lib.fileset.toSource {
            root = ./server;
            fileset = lib.fileset.unions [
              ./server/Cargo.toml
              ./server/Cargo.lock
              ./server/README.md
              ./server/capabilities.toml
              ./server/crates
              ./server/extensions
              ./server/vendor
              ./server/wit
            ];
          };
          baseArgs = {
            pname = "waddle-server";
            version = "0.1.0";
            src = serverPackageSrc;
            extraDummyScript = patchedDependenciesDummyScript;
            strictDeps = true;
            cargoExtraArgs = "--locked --package waddle-server --bin waddle-server";
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.protobuf
            ];
            buildInputs = [
              pkgs.openssl
              pkgs.sqlite
            ];
          };
          checkBaseArgs = baseArgs // {
            src = serverCheckSrc;
            CUE_BRIDGE_PATH = mkCueBridge pkgs;
            nativeBuildInputs = baseArgs.nativeBuildInputs ++ [
              pkgs.go
            ];
            preBuild = ''
              export HOME="$TMPDIR"
              export GOCACHE="$TMPDIR/go-cache"
              export GOMODCACHE="$TMPDIR/go-mod-cache"
            '';
          };
          cargoArtifacts = craneLib.buildDepsOnly (
            baseArgs
            // {
              doCheck = false;
              cargoCheckExtraArgs = "";
            }
          );
          workspaceArtifacts = craneLib.buildDepsOnly (
            checkBaseArgs
            // {
              cargoExtraArgs = "--locked --workspace";
              cargoCheckExtraArgs = "--all-targets";
              cargoBuildExtraArgs = "--all-targets";
              cargoTestExtraArgs = "--all-targets --no-run";
            }
          );
          workspaceAllFeaturesArtifacts = craneLib.buildDepsOnly (
            checkBaseArgs
            // {
              cargoExtraArgs = "--locked --workspace --all-features";
              cargoCheckExtraArgs = "--all-targets";
              cargoBuildExtraArgs = "--all-targets";
              cargoTestExtraArgs = "--all-targets --no-run";
            }
          );
          xmppArtifacts = craneLib.buildDepsOnly (
            checkBaseArgs
            // {
              cargoExtraArgs = "--locked --package waddle-xmpp --features test-utils";
              cargoCheckExtraArgs = "--all-targets";
              cargoBuildExtraArgs = "--all-targets";
              cargoTestExtraArgs = "--all-targets --no-run";
            }
          );
          serverTestArtifacts = craneLib.buildDepsOnly (
            checkBaseArgs
            // {
              cargoExtraArgs = "--locked --package waddle-server --features test-support";
              cargoCheckExtraArgs = "--all-targets";
              cargoBuildExtraArgs = "--all-targets";
              cargoTestExtraArgs = "--all-targets --no-run";
            }
          );
          serverReleaseMemberArtifacts =
            assert releaseMemberLayerCoverage lib;
            mkMemberLayers {
              inherit craneLib lib;
              pname = "waddle-server";
              args = baseArgs;
              inherit cargoArtifacts;
              basePaths = serverReleaseLayerPaths.base;
              xmppPaths = serverReleaseLayerPaths.xmpp;
              domainPaths = serverReleaseLayerPaths.domain;
              excludeTests = true;
              checkCoverage = false;
              buildPhaseCargoCommand = "cargoWithProfile build ${baseArgs.cargoExtraArgs}";
            };
          waddle-server = craneLib.buildPackage (
            baseArgs
            // {
              # No member layers: substituted layers fail to resolve the
              # workspace crates (E0463), as in waddle-server-default-test
              # and waddle-server-clippy.
              inherit cargoArtifacts;
              doCheck = false;
            }
          );
          operatorRustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./operator/rust-toolchain.toml;
          operatorCraneLib = (crane.mkLib pkgs).overrideToolchain operatorRustToolchain;
          operatorPackageSrc = lib.fileset.toSource {
            root = ./operator;
            fileset = lib.fileset.unions [
              ./operator/Cargo.toml
              ./operator/Cargo.lock
              ./operator/crates
            ];
          };
          operatorBaseArgs = {
            pname = "waddle-operator";
            version = "0.1.0";
            src = operatorPackageSrc;
            strictDeps = true;
            cargoExtraArgs = "--locked --package waddle-operator --bin waddle-operator";
          };
          operatorCargoArtifacts = operatorCraneLib.buildDepsOnly (
            operatorBaseArgs
            // {
              doCheck = false;
              cargoCheckExtraArgs = "";
            }
          );
          waddle-operator = operatorCraneLib.buildPackage (
            operatorBaseArgs
            // {
              cargoArtifacts = operatorCargoArtifacts;
              doCheck = false;
              meta.mainProgram = "waddle-operator";
            }
          );
          image = pkgs.dockerTools.streamLayeredImage {
            name = "ghcr.io/waddle-social/waddle";
            tag = "nix";
            contents = [
              waddle-server
              pkgs.cacert
              pkgs.iana-etc
            ];
            fakeRootCommands = ''
              ${pkgs.dockerTools.shadowSetup}
              groupadd -r waddle
              useradd -r -g waddle -d /var/lib/waddle -s /usr/sbin/nologin waddle
              mkdir -p /app /var/lib/waddle
              chown waddle:waddle /var/lib/waddle
              # Writable scratch in the container layer, so temp files never
              # outlive a container restart.
              mkdir -p /tmp
              chmod 1777 /tmp
            '';
            enableFakechroot = true;
            config = {
              Entrypoint = [ "${lib.getExe waddle-server}" ];
              WorkingDir = "/app";
              User = "waddle:waddle";
              ExposedPorts = {
                "3000/tcp" = { };
                "5269/tcp" = { };
              };
            };
          };
          operatorImage = pkgs.dockerTools.streamLayeredImage {
            name = "ghcr.io/waddle-social/waddle-operator";
            tag = "nix";
            contents = [
              waddle-operator
              pkgs.cacert
              pkgs.iana-etc
            ];
            config = {
              Entrypoint = [ "${lib.getExe waddle-operator}" ];
              User = "65532:65532";
              ExposedPorts = {
                "8080/tcp" = { };
              };
            };
          };
        in
        {
          inherit waddle-server waddle-operator;
          waddle-server-deps = cargoArtifacts;
          waddle-server-release-members = serverReleaseMemberArtifacts;
          waddle-server-workspace-deps = workspaceArtifacts;
          waddle-server-workspace-all-features-deps = workspaceAllFeaturesArtifacts;
          waddle-server-xmpp-deps = xmppArtifacts;
          waddle-server-test-deps = serverTestArtifacts;
          default = waddle-server;
        }
        // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          waddle-server-image-stream = image;
          waddle-operator-image-stream = operatorImage;
          # Fail before compiling if a CI runner cannot create the namespaces
          # required by the four co-located test sandboxes.
          waddle-ci-sandbox-probe =
            pkgs.runCommand "waddle-ci-sandbox-probe"
              {
                preferLocalBuild = true;
                allowSubstitutes = false;
              }
              ''
                echo "WADDLE_CI_METRIC phase=sandbox_probe success=true"
                touch "$out"
              '';
          waddle-server-test-archive = serverTestArchive;
          waddle-server-test-shard-1 = mkServerTestShard 1;
          waddle-server-test-shard-2 = mkServerTestShard 2;
          waddle-server-test-shard-3 = mkServerTestShard 3;
          waddle-server-test-shard-4 = mkServerTestShard 4;

        }
        // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          linux = mkWaddleLinux pkgs;
        }
        // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux (
          lib.concatMapAttrs (
            name: lane:
            {
              "waddle-server-test-archive-bench-${name}" = mkServerTestArchive lane;
            }
            // lib.listToAttrs (
              map (
                partition:
                lib.nameValuePair "waddle-server-test-shard-${toString partition}-bench-${name}" (
                  mkServerTestShardFor lane partition
                )
              ) [ 1 2 3 4 ]
            )
          ) (lib.mapAttrs (name: lane: lane // { benchmarkName = name; }) benchmarkShardLanes)
        )
      );

      checks = forAllSystems (
        system:
        let
          pkgs = mkPkgs system;
          lib = pkgs.lib;
          rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./server/rust-toolchain.toml;
          craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;
          observerRelease = builtins.fromJSON (builtins.readFile ./server/observer-release.json);
          releasedJevGuest =
            pkgs.runCommand "jev-judgments-generation-${toString observerRelease.generation}.wasm"
              {
                nativeBuildInputs = [
                  pkgs.python3
                  pkgs.oras
                ];
                SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
                outputHashMode = "flat";
                outputHashAlgo = "sha256";
                outputHash = observerRelease.wasm_sha256;
              }
              ''
                mkdir -p observer/scripts
                cp ${./server/scripts/observer_release.py} observer/scripts/observer_release.py
                cp ${./server/observer-release.json} observer/observer-release.json
                python3 observer/scripts/observer_release.py fetch > "$TMPDIR/jev.wasm"
                cp "$TMPDIR/jev.wasm" "$out"
              '';
          serverCheckFiles = lib.fileset.unions [
            ./server/Cargo.toml
            ./server/Cargo.lock
            ./server/.config/nextest.toml
            ./server/README.md
            ./server/capabilities.toml
            ./server/scripts/check-poison-recovery.py
            ./server/scripts/check-rust-structure.py
            ./server/scripts/check-ingress-typed-entry.py
            ./server/scripts/ingress-typed-entry-allowlist.txt
            ./server/crates
            ./server/extensions
            ./server/vendor
            ./server/wit
          ];
          serverCheckSrc = lib.fileset.toSource {
            root = ./server;
            fileset = serverCheckFiles;
          };
          serverCargoVendor = craneLib.vendorCargoDeps { src = serverCheckSrc; };
          serverFmtSrc = serverCheckSrc;
          mkNarrowSrc =
            paths:
            craneLib.mkDummySrc {
              src = serverCheckSrc;
              extraDummyScript =
                patchedDependenciesDummyScript
                + lib.concatMapStrings (realMemberPath lib { }) (lib.unique ([ "Cargo.toml" ] ++ paths));
            };
          baseArgs = {
            pname = "waddle-server";
            version = "0.1.0";
            src = serverCheckSrc;
            extraDummyScript = patchedDependenciesDummyScript;
            strictDeps = true;
            CUE_BRIDGE_PATH = mkCueBridge pkgs;
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.protobuf
              pkgs.go
            ];
            buildInputs = [
              pkgs.openssl
              pkgs.sqlite
            ];
            preBuild = ''
              export HOME="$TMPDIR"
              export GOCACHE="$TMPDIR/go-cache"
              export GOMODCACHE="$TMPDIR/go-mod-cache"
            '';
          };
          extensionBaseArgs = {
            pname = "waddle-server";
            version = "0.1.0";
            src = serverCheckSrc;
            extraDummyScript = patchedDependenciesDummyScript;
            strictDeps = true;
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.protobuf
            ];
            buildInputs = [
              pkgs.openssl
              pkgs.sqlite
            ];
          };
          testRuntimeEnv = {
            # reqwest's platform verifier needs explicit trust roots inside
            # the Nix sandbox, including tests that only construct a client.
            SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
            WADDLE_CERTS_EPHEMERAL = "true";
            WADDLE_TEST_FIXED_ACCOUNT_ENABLED = "true";
            WADDLE_TEST_FIXED_ACCOUNT_PASSWORD = "cuenv-test-password";
            WADDLE_UPLOAD_DIR = "./uploads";
            RUST_BACKTRACE = "1";
            # Unoptimized `opt-level = 0` test futures overflow the 2 MiB
            # default worker/test thread stack; match the server's 8 MiB stack.
            RUST_MIN_STACK = "8388608";
          };
          testArgs =
            baseArgs
            // testRuntimeEnv
            // {
              # The Mimir-rules drift guard test (waddle-xmpp) reads the
              # rules file at <manifest>/../../../infrastructure/... — the
              # parent of the source root. Without this copy the guard
              # silently skips in the XMPP unit test lane (#1436).
              postUnpack = ''
                # Copy every Mimir rule file, not only waddle-reliability.yaml,
                # so a second rules file is not silently absent here.
                mkdir -p "$sourceRoot/../infrastructure/waddle.cloud/rules/mimir"
                cp ${./infrastructure/waddle.cloud/rules/mimir}/*.yaml \
                  "$sourceRoot/../infrastructure/waddle.cloud/rules/mimir/"
              '';
            };
          serverTestArgs = testArgs // {
            postUnpack = testArgs.postUnpack + ''
              cp -R ${./server/charts} "$sourceRoot/charts"
              # The observer-retention runbook parity tests (#1901) execute
              # the SQL blocks marked in this runbook.
              mkdir -p "$sourceRoot/docs/operations"
              cp ${./server/docs/operations/ingress-authority.md} \
                "$sourceRoot/docs/operations/ingress-authority.md"
            '';
          };
          # Lint/test derivations build with the `ci-test` cargo profile
          # (no LTO, codegen-units = 16, opt-level = 1) instead of the
          # production `release` profile (fat LTO, codegen-units = 1):
          # tests don't need production codegen, and LTO linking of the
          # ~200 test binaries dominated check wall-clock. Shipped builds
          # (nixBuildCi, the waddle-server package) keep release/ci.
          workspaceAllFeaturesArtifacts = craneLib.buildDepsOnly (
            baseArgs
            // {
              CARGO_PROFILE = "ci-test";
              cargoExtraArgs = "--locked --workspace --all-features";
              cargoCheckExtraArgs = "--all-targets";
              cargoBuildExtraArgs = "--all-targets";
              cargoTestExtraArgs = "--all-targets --no-run";
            }
          );
          xmppArtifacts = craneLib.buildDepsOnly (
            baseArgs
            // {
              CARGO_PROFILE = "ci-test";
              cargoExtraArgs = "--locked --package waddle-xmpp --features test-utils";
              cargoCheckExtraArgs = "--all-targets";
              cargoBuildExtraArgs = "--all-targets";
              cargoTestExtraArgs = "--all-targets --no-run";
            }
          );
          serverTestArtifacts = craneLib.buildDepsOnly (
            baseArgs
            // {
              CARGO_PROFILE = "ci-test";
              cargoExtraArgs = "--locked --package waddle-server --features test-support";
              cargoCheckExtraArgs = "--all-targets";
              cargoBuildExtraArgs = "--all-targets";
              cargoTestExtraArgs = "--all-targets --no-run";
            }
          );
          ciServerArtifacts = craneLib.buildDepsOnly (
            baseArgs
            // {
              CARGO_PROFILE = "ci";
              cargoExtraArgs = "--locked --package waddle-server --bin waddle-server";
              cargoCheckExtraArgs = "";
              cargoBuildExtraArgs = "";
              cargoTestExtraArgs = "";
            }
          );
          extensionWasmArtifacts = craneLib.buildDepsOnly (
            extensionBaseArgs
            // {
              CARGO_BUILD_TARGET = "wasm32-wasip2";
              cargoExtraArgs = "--locked --package ai-chatbot --package decision-polls --package github --package link-board --package jev-judgments";
              cargoCheckExtraArgs = "";
              cargoBuildExtraArgs = "";
              cargoTestExtraArgs = "";
              doCheck = false;
            }
          );
          extensionRuntimeArtifacts = craneLib.buildDepsOnly (
            extensionBaseArgs
            // {
              CARGO_PROFILE = "ci-test";
              cargoExtraArgs = "--locked --package waddle-extensions";
              cargoCheckExtraArgs = "--all-targets";
              cargoBuildExtraArgs = "--all-targets";
              cargoTestExtraArgs = "--all-targets --no-run";
            }
          );
          xmppNarrowPaths = [
            ".config/nextest.toml"
            "wit"
            "crates/waddle-xmpp"
            "crates/waddle-xmpp-core"
            "crates/waddle-extensions"
            "crates/waddle-broker-core"
            "crates/waddle-sfu"
            "crates/waddle-tenancy"
          ];
          serverXepTestItSrc = builtins.path {
            path = ./server/crates/waddle-server/tests/it;
            name = "waddle-server-xep-it";
            filter =
              path: _type:
              let
                rel = lib.removePrefix "${toString ./server/crates/waddle-server/tests/it}/" (toString path);
              in
              rel == "main.rs" || lib.hasPrefix "xep" rel;
          };
          # Test lanes link workspace members with mold; Cargo fingerprints
          # the wrapper, so member layers must set it exactly as the lane does.
          testLinkerSetup = lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
            export RUSTC_WORKSPACE_WRAPPER=${mkTestRustcWrapper pkgs}
          '';
          clippyCargoArgs = "--locked --workspace --all-features";
          clippyExtraArgs = "--all-targets -- -D warnings";
          doctestCargoArgs = "--locked --workspace --all-features --exclude waddle-server";
          doctestExtraArgs = "--doc";
          # Warm doctests for base members only; waddle-server edits do not
          # invalidate either doctestBaseArtifacts or waddle-server-doctest.
          doctestBaseArtifacts = mkMemberLayers {
            inherit craneLib lib;
            pname = "waddle-server-doctest";
            cargoArtifacts = workspaceAllFeaturesArtifacts;
            includeXmppLayer = false;
            includeDomainLayer = false;
            args =
              baseArgs
              // testRuntimeEnv
              // {
                CARGO_PROFILE = "ci-test";
                CARGO_BUILD_JOBS = "1";
              };
            buildPhaseCargoCommand = "cargoWithProfile test ${doctestCargoArgs} ${doctestExtraArgs}";
          };
          mkXmppServerTests =
            { pname, args }:
            let
              xmppServerMemberArtifacts = mkMemberLayers {
                inherit craneLib lib pname;
                cargoArtifacts = serverTestArtifacts;
                args = builtins.removeAttrs args [ "preCheck" ] // {
                  CARGO_PROFILE = "ci-test";
                  CARGO_BUILD_JOBS = "1";
                  nativeBuildInputs = args.nativeBuildInputs ++ [ pkgs.cargo-nextest ];
                };
                buildPhaseCargoCommand = ''
                  ${testLinkerSetup}
                  ${layerNextest} ${xmppServerNextestArgs}
                '';
              };
            in
            craneLib.cargoNextest (
              args
              // {
                inherit pname;
                doInstallCargoArtifacts = false;
                CARGO_PROFILE = "ci-test";
                # Keep one rustc job on 16 GB GitHub runners to avoid OOM.
                CARGO_BUILD_JOBS = "1";
                cargoArtifacts = xmppServerMemberArtifacts;
                cargoExtraArgs = "--locked --package waddle-server --features test-support";
                cargoNextestExtraArgs = "--profile ci --lib --tests";
                checkPhase = ''
                  runHook preCheck
                  ${lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
                    export RUSTC_WORKSPACE_WRAPPER=${mkTestRustcWrapper pkgs}
                    echo "WADDLE_CI_METRIC lane=xmpp-server phase=compile linker=mold version=${pkgs.mold.version}"
                  ''}
                  # Match the archive's compiler improvements while retaining
                  # this lane's default-feature coverage and dependency cache.
                  nextest_args=(${xmppServerNextestArgs})
                  echo "WADDLE_CI_METRIC lane=xmpp-server phase=compile waddle_server_opt_level=0 waddle_xmpp_opt_level=0 dependency_profile_unchanged=true"
                  ${pkgs.time}/bin/time -f 'WADDLE_CI_METRIC lane=xmpp-server phase=compile elapsed_seconds=%e user_seconds=%U system_seconds=%S cpu=%P max_process_rss_kib=%M exit_code=%x' \
                    cargo nextest run "''${nextest_args[@]}" --no-run --timings
                  ${pkgs.time}/bin/time -f 'WADDLE_CI_METRIC lane=xmpp-server phase=tests elapsed_seconds=%e user_seconds=%U system_seconds=%S cpu=%P max_process_rss_kib=%M exit_code=%x' \
                    cargo nextest run "''${nextest_args[@]}"
                  runHook postCheck
                '';
              }
            );
          # The full `--all-features` workspace test suite main publishes
          # behind (`mainTest`), reusing workspaceAllFeaturesArtifacts and
          # ci-test (with workspace debug assertions & overflow checks on).
          defaultTestCargoArgs = "--locked --workspace --all-features";
          defaultTestNextestArgs = "--profile ci --all-targets --config profile.ci-test.package.waddle-server.opt-level=0 --config profile.ci-test.package.waddle-xmpp.opt-level=0 --config profile.ci-test.package.waddle-db.opt-level=0 --config profile.ci-test.package.waddle-permissions.opt-level=0 --config profile.ci-test.package.waddle-s2s.opt-level=0 --config profile.ci-test.package.waddle-sm.opt-level=0";
          defaultTestArgs = serverTestArgs // {
            CARGO_PROFILE = "ci-test";
            # The main profile runner has 16 GB; one waddle-server test
            # compile can use most of it.
            CARGO_BUILD_JOBS = "1";
          };
          # Keep the frequently edited server out of a single, complete
          # snapshot. Overlaying several incremental tarballs can restore
          # obsolete stub artifacts alongside real workspace libraries.
          defaultTestCommand = ''--cargo-profile "$CARGO_PROFILE" ${defaultTestCargoArgs} ${defaultTestNextestArgs}'';
          defaultMemberArtifacts = mkMemberLayers {
            inherit craneLib lib;
            pname = "waddle-server-default-test";
            cargoArtifacts = workspaceAllFeaturesArtifacts;
            # Only waddle-server's integration harness uses this dev dependency.
            # Compile it alongside its caller so a fixture edit leaves the
            # non-server snapshot reusable, without adding another archive.
            basePaths = lib.remove "crates/waddle-ws-test-support" memberLayerPaths.domain;
            includeXmppLayer = false;
            args = defaultTestArgs // {
              nativeBuildInputs = defaultTestArgs.nativeBuildInputs ++ [ pkgs.cargo-nextest ];
              doCompressAndInstallFullArchive = true;
              NIX_NO_SELF_RPATH = "1";
            };
            buildPhaseCargoCommand = ''
              ${testLinkerSetup}
              ${layerNextest} ${defaultTestCommand}
            '';
          };
          # Only compilation may retry. A test failure always fails the gate.
          defaultArchive = craneLib.cargoNextest (
            defaultTestArgs
            // {
              pname = "waddle-server-default-test";
              doInstallCargoArtifacts = false;
              NIX_NO_SELF_RPATH = "1";
              cargoArtifacts = defaultMemberArtifacts;
              checkPhase = ''
                runHook preCheck
                ${testLinkerSetup}
                compile_tests() {
                  cargo nextest archive ${defaultTestCommand} --archive-file "$out/tests.tar.zst" \
                    --cargo-message-format json-render-diagnostics > "$TMPDIR/compile-messages.jsonl"
                }
                if ! compile_tests 2>"$TMPDIR/compile.log"; then
                  cat "$TMPDIR/compile.log" >&2
                  grep -qF 'error[E0463]' "$TMPDIR/compile.log" "$TMPDIR/compile-messages.jsonl" || exit 1
                  echo "WADDLE_CI_METRIC phase=compile member_layer_fallback=1"
                  cargo clean
                  inheritCargoArtifacts ${workspaceAllFeaturesArtifacts}
                  compile_tests
                else
                  cat "$TMPDIR/compile.log" >&2
                fi
                cargo nextest list ${defaultTestCommand} --message-format json > "$out/inventory.json"
                mkdir -p "$out"
                ${pkgs.python3}/bin/python3 ${./server/scripts/check_member_layer_reuse.py} \
                  "$TMPDIR/compile-messages.jsonl" --root "$PWD" --report-only --output "$out/member-reuse.json"
                runHook postCheck
              '';
            }
          );
          # The Linux profile has eight cores. Keep the two test processes
          # on disjoint CPUs for suites that reserve all available threads.
          defaultShardCount = if pkgs.stdenv.hostPlatform.isLinux then 2 else 1;
          defaultShards = lib.genList (
            index:
            let
              partition = toString (index + 1);
            in
            pkgs.stdenvNoCC.mkDerivation (testRuntimeEnv // {
              inherit (defaultTestArgs) version src strictDeps postUnpack preBuild;
              pname = "waddle-server-default-shard-${partition}";
              dontConfigure = true;
              dontFixup = true;
              buildPhase = ''
                runHook preBuild
                ${lib.optionalString (defaultShardCount > 1) ''
                  cores=$(( $(nproc) / ${toString defaultShardCount} ))
                  if (( cores > 0 )); then
                    ${pkgs.python3}/bin/python3 ${./server/scripts/pin-nextest-shard.py} \
                      --parent-pid "$$" --partition ${partition} --count ${toString defaultShardCount} --cores "$cores"
                  fi
                ''}
                mkdir -p "$TMPDIR/extracted"
                ${pkgs.cargo-nextest}/bin/cargo-nextest nextest run --profile ci \
                  --archive-file ${defaultArchive}/tests.tar.zst --extract-to "$TMPDIR/extracted" \
                  --workspace-remap "$PWD" --partition hash:${partition}/${toString defaultShardCount}
                runHook postBuild
              '';
              installPhase = ''
                mkdir -p "$out"
                cp target/nextest/ci/junit.xml "$out/"
              '';
            })
          ) defaultShardCount;
          # The production test archive's environment (packages
          # mkServerTestArchive): no self RPATH, mold.
          archiveMemberArtifacts = mkMemberLayers {
            inherit craneLib lib;
            pname = "waddle-server-test-archive";
            cargoArtifacts = workspaceAllFeaturesArtifacts;
            args = serverTestArgs // {
              CARGO_PROFILE = "ci-test";
              # The production lane's job count on the 32 GB builder.
              CARGO_BUILD_JOBS = "4";
              NIX_NO_SELF_RPATH = "1";
              nativeBuildInputs = serverTestArgs.nativeBuildInputs ++ [ pkgs.cargo-nextest ];
            };
            buildPhaseCargoCommand = ''
              ${testLinkerSetup}
              ${layerNextest} ${archiveNextestArgs}
            '';
          };
        in
        {
          # Keep reusable dependency artifacts and vendored sources exposed
          # separately. Validation checks cache only their success output;
          # no downstream build consumes their full Cargo target directories.
          waddle-server-check-deps = workspaceAllFeaturesArtifacts;
          waddle-server-cargo-vendor = serverCargoVendor;
          waddle-server-fmt = craneLib.cargoFmt {
            pname = "waddle-server-fmt";
            version = "0.1.0";
            src = serverFmtSrc;
            cargoExtraArgs = "--all";
          };
          waddle-server-clippy = craneLib.cargoClippy (
            baseArgs
            // {
              doInstallCargoArtifacts = false;
              CARGO_PROFILE = "ci-test";
              # The server library and its test build each need several GiB.
              CARGO_BUILD_JOBS = "1";
              # No member layers: substituted layers fail to resolve the
              # workspace crates (E0463) in this lane.
              cargoArtifacts = workspaceAllFeaturesArtifacts;
              cargoExtraArgs = clippyCargoArgs;
              cargoClippyExtraArgs = clippyExtraArgs;
              preBuild = baseArgs.preBuild + ''
                ${pkgs.python3}/bin/python3 scripts/check-poison-recovery.py
                ${pkgs.python3}/bin/python3 scripts/check-rust-structure.py --server-only
                ${pkgs.python3}/bin/python3 scripts/check-ingress-typed-entry.py
              '';
            }
          );
          # Local entry point (`nix build .#checks.<system>.waddle-server-test`):
          # the whole all-features suite in one derivation. No CI
          # workflow builds it; CI runs the same suite as four sandboxed
          # shards (mkServerTestShard), which inherit this derivation's
          # preCheck, fixtures and environment, so keep it.
          waddle-server-test = craneLib.cargoNextest (
            serverTestArgs
            // {
              doInstallCargoArtifacts = false;
              CARGO_PROFILE = "ci-test";
              cargoArtifacts = workspaceAllFeaturesArtifacts;
              cargoExtraArgs = "--locked --workspace --all-features";
              cargoNextestExtraArgs = "--profile ci --lib --tests";
              # The waddle-server lib-test crate alone peaks at ~10 GB of
              # rustc RSS (measured 2026-09-13 in the ci-test profile;
              # codegen-units = 4 changes nothing, the peak is the frontend
              # and MIR of one very large test crate). Unbounded `-j nproc`
              # alongside the rest of the workspace exceeds the 8x16 CI runner's memory on
              # cache-miss builds and gets rustc OOM-killed (SIGKILL, no
              # diagnostics). Four jobs was at the edge (#1774); two jobs
              # still let a second multi-GB test binary compile beside the
              # lib test and was killed on four of five runs (#1775). One
              # job serialises the workspace crates (deps arrive prebuilt
              # from the cached artifacts) so the single 10 GB peak is the
              # whole budget, and rustc still uses every core for codegen.
              CARGO_BUILD_JOBS = "1";
            }
          );
          waddle-server-default-test = pkgs.runCommand "waddle-server-default-test" { } ''
            set -o pipefail
            mkdir -p "$out"
            cp ${defaultArchive}/member-reuse.json "$out/"
            ${pkgs.python3}/bin/python3 ${./server/scripts/check_nextest_shards.py} \
              --merge-junit "$out/junit.xml" --count ${toString defaultShardCount} \
              ${defaultArchive}/inventory.json ${lib.concatMapStringsSep " " (shard: "${shard}/junit.xml") defaultShards} \
              | tee "$out/coverage.json"
          '';
          waddle-server-doctest = craneLib.cargoTest (
            baseArgs
            // testRuntimeEnv
            // {
              pname = "waddle-server-doctest";
              src = mkNarrowSrc memberLayerPaths.domain;
              cargoVendorDir = serverCargoVendor;
              doInstallCargoArtifacts = false;
              CARGO_PROFILE = "ci-test";
              # Keep one rustc job on 16 GB runners to avoid OOM.
              CARGO_BUILD_JOBS = "1";
              cargoArtifacts = doctestBaseArtifacts;
              cargoExtraArgs = doctestCargoArgs;
              cargoTestExtraArgs = doctestExtraArgs;
            }
          );
          waddle-server-ci-build = craneLib.cargoBuild (
            baseArgs
            // {
              pname = "waddle-server-ci-build";
              doInstallCargoArtifacts = false;
              CARGO_PROFILE = "ci";
              cargoArtifacts = ciServerArtifacts;
              cargoExtraArgs = "--locked --package waddle-server --bin waddle-server";
            }
          );
          waddle-server-extension-modules = craneLib.cargoBuild (
            extensionBaseArgs
            // {
              pname = "waddle-server-extension-modules";
              src = mkNarrowSrc [
                "wit"
                "extensions/ai-chatbot"
                "extensions/decision-polls"
                "extensions/github"
                "extensions/jev-judgments"
                "extensions/link-board"
              ];
              cargoVendorDir = serverCargoVendor;
              CARGO_BUILD_TARGET = "wasm32-wasip2";
              cargoArtifacts = extensionWasmArtifacts;
              cargoExtraArgs = "--locked --package ai-chatbot --package decision-polls --package github --package link-board --package jev-judgments";
              # Publish these exact immutable outputs instead of compiling
              # the same extensions again in the publication job.
              doInstallCargoArtifacts = false;
              installPhaseCommand = ''
                mkdir -p "$out/wasm"
                for module in ai_chatbot decision_polls github link_board jev_judgments; do
                  wasm="''${CARGO_TARGET_DIR:-target}/wasm32-wasip2/release/$module.wasm"
                  test -s "$wasm"
                  cp "$wasm" "$out/wasm/$module.wasm"
                done
              '';
            }
          );
          waddle-server-extension-runtime = craneLib.cargoTest (
            extensionBaseArgs
            // testRuntimeEnv
            // {
              pname = "waddle-server-extension-runtime";
              src = mkNarrowSrc [
                "wit"
                "crates/waddle-extensions"
                "crates/waddle-broker-core"
              ];
              cargoVendorDir = serverCargoVendor;
              doInstallCargoArtifacts = false;
              CARGO_PROFILE = "ci-test";
              cargoArtifacts = extensionRuntimeArtifacts;
              cargoExtraArgs = "--locked --package waddle-extensions";
              cargoTestExtraArgs = "--test it -- jev_guest_runtime::";
              WADDLE_JEV_GUEST_WASM = "${
                self.checks.${system}.waddle-server-extension-modules
              }/wasm/jev_judgments.wasm";
              preCheck = ''
                test -s "$WADDLE_JEV_GUEST_WASM"
                test -s "${releasedJevGuest}"
              '';
              postCheck = ''
                WADDLE_JEV_GUEST_WASM="${releasedJevGuest}" \
                  cargo test --profile ci-test --locked --package waddle-extensions --test it -- jev_guest_runtime::
              '';
            }
          );
          waddle-server-xmpp-unit-tests = craneLib.cargoNextest (
            testArgs
            // {
              pname = "waddle-server-xmpp-unit-tests";
              src = mkNarrowSrc xmppNarrowPaths;
              cargoVendorDir = serverCargoVendor;
              doInstallCargoArtifacts = false;
              CARGO_PROFILE = "ci-test";
              cargoArtifacts = xmppArtifacts;
              cargoExtraArgs = "--locked --package waddle-xmpp --features test-utils";
              cargoNextestExtraArgs = "--profile ci --lib";
            }
          );
          waddle-server-xmpp-server-tests = mkXmppServerTests {
            pname = "waddle-server-xmpp-server-tests";
            args = serverTestArgs;
          };
          waddle-server-xmpp-server-sqlite-tests = mkXmppServerTests {
            pname = "waddle-server-xmpp-server-sqlite-tests";
            args = serverTestArgs;
          };
          waddle-server-xmpp-cue-e2e = craneLib.cargoNextest (
            serverTestArgs
            // {
              pname = "waddle-server-xmpp-cue-e2e";
              doInstallCargoArtifacts = false;
              CARGO_PROFILE = "ci-test";
              cargoArtifacts = serverTestArtifacts;
              cargoExtraArgs = "--locked --package waddle-server --features test-support";
              cargoNextestExtraArgs = "--profile ci --test it -E 'test(/^xmpp_e2e_cue::/)'";
            }
          );
          waddle-server-xmpp-xep-integration = craneLib.cargoNextest (
            testArgs
            // {
              pname = "waddle-server-xmpp-xep-integration";
              src = mkNarrowSrc xmppNarrowPaths;
              cargoVendorDir = serverCargoVendor;
              # Keep testArgs.postUnpack (waddle-xmpp --tests also runs lib unit
              # tests reading mimir/*.yaml), and copy xep_suite_conformance inputs.
              postUnpack = testArgs.postUnpack + ''
                rm -rf "$sourceRoot/crates/waddle-server/tests/it"
                mkdir -p "$sourceRoot/crates/waddle-server/tests"
                cp -R ${serverXepTestItSrc} "$sourceRoot/crates/waddle-server/tests/it"
                chmod -R u+w "$sourceRoot/crates/waddle-server/tests/it"
              '';
              doInstallCargoArtifacts = false;
              CARGO_PROFILE = "ci-test";
              cargoArtifacts = xmppArtifacts;
              cargoExtraArgs = "--locked --package waddle-xmpp --features test-utils";
              cargoNextestExtraArgs = "--profile ci --tests";
            }
          );
        }
        // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          # Workspace members other than waddle-server, compiled for the
          # production test archive (packages mkServerTestArchive).
          waddle-server-test-archive-members = archiveMemberArtifacts;
        }
      );

      devShells = forAllSystems (
        system:
        let
          pkgs = mkPkgs system;
          rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./server/rust-toolchain.toml;
          # cuenv 0.81.1's CUE schema declares language version v0.18.0.
          # Verified cue v0.18.0-rc.4 evaluates `cue vet .` in server/ (~4s),
          # resolving the 0.17.1 hang (#1763). Covers the CLI only; the cuengine
          # crate is pinned separately in server/Cargo.lock.
          cue = pkgs.stdenvNoCC.mkDerivation rec {
            pname = "cue";
            version = "0.18.0-rc.4";
            src =
              let
                release =
                  platform: sha256:
                  pkgs.fetchurl {
                    url = "https://github.com/cue-lang/cue/releases/download/v${version}/cue_v${version}_${platform}.tar.gz";
                    inherit sha256;
                  };
              in
              {
                "aarch64-darwin" = release "darwin_arm64" "38db5a5fe02bca48f18d664170d4e2f655745e93711b8df30e5e37ed71f04f51";
                "x86_64-darwin" = release "darwin_amd64" "35ba0bd4c9a2ff4ce67d3f16bb907427ab76785b2dd278f7da9c4a94321d811b";
                "aarch64-linux" = release "linux_arm64" "3ef06173e42984e395c02f6665f6ac640767d5ce3c389f0d9ffb5f5812a3cfbd";
                "x86_64-linux" = release "linux_amd64" "08958dff38118e7461e6bf689e329ff547f090217010f5689109fb95eacb7366";
              }
              .${system};
            dontConfigure = true;
            dontBuild = true;
            unpackPhase = ''
              tar -xzf "$src" cue
            '';
            installPhase = ''
              install -Dm755 cue "$out/bin/cue"
            '';
          };
          # Bun matches the version developers run locally, so `bun install
          # --frozen-lockfile` in CI accepts lockfiles written on a laptop
          # (1.3.x and 1.4.x serialize bun.lock differently).
          bun = pkgs.bun.overrideAttrs (
            finalAttrs: prev: {
              version = "1.4.4";
              src = finalAttrs.passthru.sources.${system};
              passthru = prev.passthru // {
                sources =
                  let
                    release =
                      file: hash:
                      pkgs.fetchurl {
                        url = "https://github.com/oven-sh/bun/releases/download/bun-v${finalAttrs.version}/bun-${file}.zip";
                        inherit hash;
                      };
                  in
                  {
                    "aarch64-darwin" = release "darwin-aarch64" "sha256-wkDX8My5DCY6hJ/NsJt+5iYw2SE0jtaq/ahrnVd7xRA=";
                    "aarch64-linux" = release "linux-aarch64" "sha256-uqa7NvUdblhWHgK76oJQOKnfRU9nPW13bou/hvjHhQ4=";
                    "x86_64-linux" = release "linux-x64-baseline" "sha256-4ERutVmVdy65iUvrrppr42jZhai5Jx7hJEhvmUbu3XY=";
                  };
              };
            }
          );
          # Bundled formal verification tools for `nix develop` (TLA+/Quint, Verus, P/PObserve)
          # without altering the workspace Rust toolchain (1.98.1 in server/rust-toolchain.toml).
          verusRustToolchain = pkgs.rust-bin.stable."1.100.0".minimal;
          verus = pkgs.stdenv.mkDerivation rec {
            pname = "verus";
            version = "0.2026.11.22.1ce6a59";
            src =
              let
                release =
                  platform: hash:
                  pkgs.fetchurl {
                    url = "https://github.com/verus-lang/verus/releases/download/release/${version}/verus-${version}-${platform}.zip";
                    inherit hash;
                  };
              in
              {
                "x86_64-linux" = release "x86-linux" "sha256-yVXVlYh39PkHzOgKqZbUI5pIGYSCnYLjJZOMe/JCsNs=";
                "aarch64-linux" = release "arm64-linux" "sha256-aeBZ4CVs39SM5fZbcraNxUrFxA4oeOBxld2H+ytYLA4=";
                "x86_64-darwin" = release "x86-macos" "sha256-mDNELI1ALzKaHqLP8BF+d+BACQMSYNbIi4x3HfG2mYI=";
                "aarch64-darwin" = release "arm64-macos" "sha256-jv0ha20QS/pP6UY3P+fSYK0NthPCxx0HR0TxyR7aHk0=";
              }
              .${system};
            nativeBuildInputs =
              [
                pkgs.unzip
                pkgs.makeWrapper
              ]
              ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.autoPatchelfHook ];
            buildInputs =
              [ verusRustToolchain ]
              ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.stdenv.cc.cc.lib ];
            dontConfigure = true;
            dontBuild = true;
            unpackPhase = ''
              unzip -q "$src" -d unpacked
            '';
            installPhase = ''
              runHook preInstall
              source_root=$(find unpacked -mindepth 1 -maxdepth 1 -type d | head -n 1)
              mkdir -p "$out/bin" "$out/libexec/verus"
              cp -R "$source_root"/. "$out/libexec/verus/"
              for exe in verus rust_verify z3 cargo-verus; do
                if [ -f "$out/libexec/verus/$exe" ]; then
                  chmod 0755 "$out/libexec/verus/$exe"
                fi
              done
              makeWrapper "$out/libexec/verus/verus" "$out/bin/verus" \
                --set VERUS_USE_RUSTUP 0 \
                --set VERUS_Z3_PATH "$out/libexec/verus/z3" \
                --unset RUSTUP_TOOLCHAIN \
                --prefix PATH : "${verusRustToolchain}/bin" \
                --prefix ${if pkgs.stdenv.hostPlatform.isDarwin then "DYLD_LIBRARY_PATH" else "LD_LIBRARY_PATH"} : "${verusRustToolchain}/lib"
              runHook postInstall
            '';
          };
          p-lang = pkgs.stdenvNoCC.mkDerivation rec {
            pname = "p-lang";
            version = "3.1.0";
            src = pkgs.fetchurl {
              url = "https://api.nuget.org/v3-flatcontainer/p/${version}/p.${version}.nupkg";
              hash = "sha256-sqIS47GvG/L9ybgImdopAdZiXRouR41HjjACiHKkvcE=";
            };
            nativeBuildInputs = [
              pkgs.unzip
              pkgs.makeWrapper
            ];
            dontConfigure = true;
            dontBuild = true;
            unpackPhase = ''
              unzip -q "$src" -d unpacked
            '';
            installPhase = ''
              runHook preInstall
              mkdir -p "$out/bin" "$out/share/p"
              cp -R unpacked/tools/net8.0/any/. "$out/share/p/"
              makeWrapper "${pkgs.dotnetCorePackages.runtime_8_0}/bin/dotnet" "$out/bin/p" \
                --add-flags "$out/share/p/p.dll" \
                --set DOTNET_ROOT "${pkgs.dotnetCorePackages.runtime_8_0}" \
                --prefix PATH : "${pkgs.temurin-bin-21}/bin"
              runHook postInstall
            '';
          };
        in
        {
          # Small shell for scripts/quality/run.sh: the analysis tools only, no
          # Rust toolchain or cluster tooling. Uses the host cargo and bun.
          quality = pkgs.mkShell {
            packages = [
              pkgs.python3
              pkgs.cargo-deny
              pkgs.cargo-machete
              pkgs.cargo-modules
              pkgs.cargo-llvm-cov
              pkgs.cargo-fuzz
              pkgs.rust-code-analysis
            ];
          };
          default = pkgs.mkShell {
            buildInputs = [
              pkgs.openssl
              pkgs.sqlite
            ];
            PKG_CONFIG_PATH = "${pkgs.openssl.dev}/lib/pkgconfig";
            packages = [
              rustToolchain
              bun
              pkgs.nodejs_22
              pkgs.python3
              pkgs.go
              cue
              pkgs.kubectl
              pkgs.kubernetes-helm
              pkgs.just
              pkgs.jujutsu
              pkgs.cargo-chef
              pkgs.cargo-nextest
              # Code-quality analysis (scripts/quality/run.sh)
              pkgs.cargo-deny
              pkgs.cargo-machete
              pkgs.cargo-modules
              pkgs.cargo-llvm-cov
              pkgs.cargo-fuzz
              pkgs.rust-code-analysis
              pkgs.wasm-pack
              pkgs.teleport
              pkgs.openssl
              pkgs.pkg-config
              pkgs.protobuf
              pkgs.oras
              pkgs.fluxcd
              pkgs.yq-go
              # Alerts-as-code (#1324): rule lint on PRs + ruler sync
              # on main push need mimirtool and lokitool.
              pkgs.mimir
              pkgs.grafana-loki
              # Alert rule unit tests (promtool, in the `cli` output) and
              # the OTLP name-translation contract (prometheus server).
              pkgs.prometheus
              pkgs.prometheus.cli
              # Android app (apps/android): JDK for sdkmanager/Gradle,
              # cargo-ndk for the jniLibs cross-build, gh for the release
              # APK upload task. The Android SDK itself is provisioned by
              # scripts/setup-android-sdk.sh, not nix.
              pkgs.temurin-bin-21
              pkgs.cargo-ndk
              pkgs.gh
              pkgs.quint
              verus
              p-lang
            ] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
              # Headless browser for chat smoke tests. Nixpkgs only ships it on Linux.
              pkgs.chromium
            ];

            env.JAVA_HOME = "${pkgs.temurin-bin-21}";

            shellHook = ''
              echo "waddle dev shell"
              echo "  rust: $(rustc --version)"
              echo "  bun:  $(bun --version)"
              echo "  node: $(node --version)"
            '';
          };

          operator =
            let
              toolchain = pkgs.rust-bin.fromRustupToolchainFile ./operator/rust-toolchain.toml;
              vendor = (crane.mkLib pkgs).vendorCargoDeps { cargoLock = ./operator/Cargo.lock; };
              generateCrd = pkgs.writeShellScriptBin "waddle-operator-crd" ''
                # Rust's bundled lld wrapper resolves /proc/self/exe, which is
                # unavailable inside the network-isolated cuenv Linux sandbox.
                exec ${toolchain}/bin/cargo run --config ${vendor}/config.toml \
                  --config 'target.x86_64-unknown-linux-gnu.rustflags=["-C", "linker-features=-lld"]' \
                  --offline --locked -p waddle-operator -- crd "$@"
              '';
            in
            pkgs.mkShell {
              shellHook = builtins.readFile ./ci/cache/nix-shell-hook.sh;
              packages = [
                toolchain
                generateCrd
                pkgs.cargo-nextest
                pkgs.python3
                # publishGitops renders ./waddle-operator with the pinned
                # image digest and pushes it as a Flux OCI artifact.
                pkgs.oras
                pkgs.fluxcd
                pkgs.kubectl
                pkgs.yq-go
              ];
            };
        }
        // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          # Linux desktop client (apps/linux): its own shell so GTK never
          # enters the server's CI closure.
          linux = pkgs.mkShell {
            shellHook =
              builtins.readFile ./ci/cache/nix-shell-hook.sh
              # `cargo run` is not wrapped by wrapGAppsHook4 like
              # `nix run .#linux`, so GTK finds no icon theme or GSettings
              # schemas unless they are on XDG_DATA_DIRS.
              + ''
                export XDG_DATA_DIRS="${pkgs.adwaita-icon-theme}/share:${pkgs.hicolor-icon-theme}/share:${pkgs.gtk4}/share/gsettings-schemas/${pkgs.gtk4.name}:${pkgs.gsettings-desktop-schemas}/share/gsettings-schemas/${pkgs.gsettings-desktop-schemas.name}''${XDG_DATA_DIRS:+:$XDG_DATA_DIRS}"
              '';
            packages = [
              rustToolchain
              pkgs.pkg-config
              pkgs.blueprint-compiler
              pkgs.desktop-file-utils
              pkgs.appstream
              # Call media: libwebrtc's prebuilt archive (fetched by the
              # livekit crate's build script) is built against Chromium's
              # libc++, and its C++ bridges need clang 21 or later to
              # compile against it.
              pkgs.clang_21
            ];
            buildInputs = [
              pkgs.gtk4
              pkgs.libadwaita
              # Decoding shared images within a pixel budget.
              pkgs.gdk-pixbuf
            ];
            env.CXX = "${pkgs.clang_21}/bin/clang++";
            # The Polar Huddle fonts, added to the system's. Outside nix,
            # `cargo run` falls back to the system font.
            env.FONTCONFIG_FILE = waddleFontsConf pkgs;
            # The toolchain's linker leaves no runtime path to the GTK
            # stack, so `cargo run` and tests that touch GTK need this to
            # find the libraries. libwebrtc opens PulseAudio and ALSA at
            # run time.
            env.LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath [
              pkgs.libpulseaudio
              pkgs.alsa-lib
              pkgs.gtk4
              pkgs.libadwaita
              pkgs.gdk-pixbuf
              pkgs.glib
              pkgs.graphene
              pkgs.pango
              pkgs.cairo
              pkgs.harfbuzz
            ];
          };
        }
      );
    };
}
