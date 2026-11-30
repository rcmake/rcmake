# SPDX-License-Identifier: MIT OR Apache-2.0
{
  description = "Native Rust drop-in replacement for CMake 4.5.1";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # Nixpkgs 26.11 dropped x86_64-darwin. Only that system reads this input.
    nixpkgs-x86_64-darwin.url = "github:NixOS/nixpkgs/nixpkgs-26.05-darwin";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      nixpkgs-x86_64-darwin,
      rust-overlay,
    }:
    let
      inherit (nixpkgs) lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      version = (lib.importTOML ./Cargo.toml).workspace.package.version;

      forAllSystems =
        f:
        lib.genAttrs systems (
          system:
          let
            source = if system == "x86_64-darwin" then nixpkgs-x86_64-darwin else nixpkgs;
            pkgs = import source {
              inherit system;
              overlays = [ rust-overlay.overlays.default ];
            };
            toolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
          in
          f { inherit system pkgs toolchain; }
        );
    in
    {
      packages = forAllSystems (
        { pkgs, toolchain, ... }:
        let
          rustPlatform = pkgs.makeRustPlatform {
            cargo = toolchain;
            rustc = toolchain;
          };

          wefti = rustPlatform.buildRustPackage {
            pname = "wefti";
            inherit version;
            src = self;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [
              "-p"
              "wefti-cli"
              "--bin"
              "wefti"
              "-p"
              "wefti-harness"
              "--bin"
              "wefti-verify"
            ];
            # The tests need the CMake oracle and host compilers.
            doCheck = false;

            # The executables are in libexec, next to the compatibility links.
            # CMAKE_COMMAND then names `cmake` when a user starts a `cmake` link.
            postInstall = ''
              libexec=$out/libexec/wefti
              mkdir -p $libexec/bin $libexec/share $out/share/doc/wefti/third_party

              mv $out/bin/wefti $out/bin/wefti-verify $libexec/bin/
              for tool in cmake ctest cpack ccmake wefti-lsp; do
                ln -s wefti $libexec/bin/$tool
              done
              ln -s ../libexec/wefti/bin/wefti $out/bin/wefti
              ln -s ../libexec/wefti/bin/wefti-verify $out/bin/wefti-verify
              ln -s wefti $out/bin/wefti-lsp

              # Keep bundled modules under libexec so wefti never collides with nixpkgs#cmake in a Nix profile.
              cp -R modules/cmake-4.5 $libexec/share/cmake-4.5

              install -Dm644 docs/man/wefti.1 $out/share/man/man1/wefti.1
              # ccmake.1 conflicts with the CMake package, so only wefti-dropin links it.
              install -Dm644 docs/man/ccmake.1 $libexec/share/man/man1/ccmake.1
              install -Dm644 completions/wefti.bash $out/share/bash-completion/completions/wefti
              install -Dm644 completions/_wefti $out/share/zsh/site-functions/_wefti
              install -Dm644 completions/wefti.fish $out/share/fish/vendor_completions.d/wefti.fish
              install -Dm644 completions/wefti.ps1 $out/share/wefti/completions/wefti.ps1

              install -Dm644 -t $out/share/doc/wefti LICENSE-MIT LICENSE-APACHE THIRD_PARTY_NOTICES.md
              cp -R third_party/licences $out/share/doc/wefti/third_party/licences
            '';

            meta = {
              description = "Native Rust drop-in replacement for CMake 4.5.1";
              homepage = "https://github.com/wefti/wefti";
              # The Rust engine is MIT OR Apache-2.0. The bundled modules are BSD-3-Clause.
              license = with lib.licenses; [
                mit
                asl20
                bsd3
              ];
              mainProgram = "wefti";
              platforms = systems;
            };
          };

          wefti-dropin = pkgs.symlinkJoin {
            name = "wefti-dropin-${version}";
            paths = [ wefti ];
            postBuild = ''
              for tool in cmake ctest cpack ccmake; do
                ln -s ${wefti}/libexec/wefti/bin/$tool $out/bin/$tool
              done
              ln -s ${wefti}/libexec/wefti/share/man/man1/ccmake.1 $out/share/man/man1/ccmake.1
            '';
            meta = wefti.meta // {
              mainProgram = "cmake";
            };
          };
        in
        {
          inherit wefti wefti-dropin;
          default = wefti;
        }
      );

      devShells = forAllSystems (
        { pkgs, toolchain, ... }:
        {
          default = pkgs.mkShell {
            packages = [
              toolchain
              pkgs.ninja
              pkgs.python3
            ];
          };
        }
      );

      checks = forAllSystems (
        { system, pkgs, ... }:
        let
          inherit (self.packages.${system}) wefti wefti-dropin;
        in
        {
          smoke = pkgs.runCommand "wefti-smoke" { nativeBuildInputs = [ pkgs.gnumake ]; } ''
            export HOME=$TMPDIR
            ${wefti}/bin/wefti --version > version.txt
            grep -F 'cmake version 4.5.1' version.txt
            grep -F 'wefti ${version}' version.txt
            ${wefti}/bin/wefti-verify --version | grep -F 'wefti-verify ${version}'
            ${wefti}/bin/wefti-lsp --version | grep -F 'wefti-lsp ${version}'

            cat > CMakeLists.txt <<'EOF'
            cmake_minimum_required(VERSION 4.5)
            project(NixSmoke LANGUAGES NONE)
            file(WRITE "''${CMAKE_CURRENT_BINARY_DIR}/command.txt" "''${CMAKE_COMMAND}")
            EOF
            ${wefti-dropin}/bin/cmake -S . -B build -G 'Unix Makefiles'
            grep -x '.*/libexec/wefti/bin/cmake' build/command.txt
            touch $out
          '';
        }
      );
    };
}
