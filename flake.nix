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

          rcmake = rustPlatform.buildRustPackage {
            pname = "rcmake";
            inherit version;
            src = self;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [
              "-p"
              "rcmake-cli"
              "--bin"
              "rcmake"
              "-p"
              "rcmake-harness"
              "--bin"
              "rcmake-verify"
            ];
            # The tests need the CMake oracle and host compilers.
            doCheck = false;

            # The executables are in libexec, next to the compatibility links.
            # CMAKE_COMMAND then names `cmake` when a user starts a `cmake` link.
            postInstall = ''
              libexec=$out/libexec/rcmake
              mkdir -p $libexec/bin $libexec/share $out/share/doc/rcmake/third_party

              mv $out/bin/rcmake $out/bin/rcmake-verify $libexec/bin/
              for tool in cmake ctest cpack ccmake rcmake-lsp; do
                ln -s rcmake $libexec/bin/$tool
              done
              ln -s ../libexec/rcmake/bin/rcmake $out/bin/rcmake
              ln -s ../libexec/rcmake/bin/rcmake-verify $out/bin/rcmake-verify
              ln -s rcmake $out/bin/rcmake-lsp

              # Keep bundled modules under libexec so rcmake never collides with nixpkgs#cmake in a Nix profile.
              cp -R modules/cmake-4.5 $libexec/share/cmake-4.5

              install -Dm644 docs/man/rcmake.1 $out/share/man/man1/rcmake.1
              # ccmake.1 conflicts with the CMake package, so only rcmake-dropin links it.
              install -Dm644 docs/man/ccmake.1 $libexec/share/man/man1/ccmake.1
              install -Dm644 completions/rcmake.bash $out/share/bash-completion/completions/rcmake
              install -Dm644 completions/_rcmake $out/share/zsh/site-functions/_rcmake
              install -Dm644 completions/rcmake.fish $out/share/fish/vendor_completions.d/rcmake.fish
              install -Dm644 completions/rcmake.ps1 $out/share/rcmake/completions/rcmake.ps1

              install -Dm644 -t $out/share/doc/rcmake LICENSE-MIT LICENSE-APACHE THIRD_PARTY_NOTICES.md
              cp -R third_party/licences $out/share/doc/rcmake/third_party/licences
            '';

            meta = {
              description = "Native Rust drop-in replacement for CMake 4.5.1";
              homepage = "https://github.com/rcmake/rcmake";
              # The Rust engine is MIT OR Apache-2.0. The bundled modules are BSD-3-Clause.
              license = with lib.licenses; [
                mit
                asl20
                bsd3
              ];
              mainProgram = "rcmake";
              platforms = systems;
            };
          };

          rcmake-dropin = pkgs.symlinkJoin {
            name = "rcmake-dropin-${version}";
            paths = [ rcmake ];
            postBuild = ''
              for tool in cmake ctest cpack ccmake; do
                ln -s ${rcmake}/libexec/rcmake/bin/$tool $out/bin/$tool
              done
              ln -s ${rcmake}/libexec/rcmake/share/man/man1/ccmake.1 $out/share/man/man1/ccmake.1
            '';
            meta = rcmake.meta // {
              mainProgram = "cmake";
            };
          };
        in
        {
          inherit rcmake rcmake-dropin;
          default = rcmake;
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
          inherit (self.packages.${system}) rcmake rcmake-dropin;
        in
        {
          smoke = pkgs.runCommand "rcmake-smoke" { nativeBuildInputs = [ pkgs.gnumake ]; } ''
            export HOME=$TMPDIR
            ${rcmake}/bin/rcmake --version > version.txt
            grep -F 'cmake version 4.5.1' version.txt
            grep -F 'rcmake ${version}' version.txt
            ${rcmake}/bin/rcmake-verify --version | grep -F 'rcmake-verify ${version}'
            ${rcmake}/bin/rcmake-lsp --version | grep -F 'rcmake-lsp ${version}'

            cat > CMakeLists.txt <<'EOF'
            cmake_minimum_required(VERSION 4.5)
            project(NixSmoke LANGUAGES NONE)
            file(WRITE "''${CMAKE_CURRENT_BINARY_DIR}/command.txt" "''${CMAKE_COMMAND}")
            EOF
            ${rcmake-dropin}/bin/cmake -S . -B build -G 'Unix Makefiles'
            grep -x '.*/libexec/rcmake/bin/cmake' build/command.txt
            touch $out
          '';
        }
      );
    };
}
