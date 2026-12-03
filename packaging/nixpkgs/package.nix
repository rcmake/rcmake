# SPDX-License-Identifier: MIT OR Apache-2.0
{
  lib,
  fetchFromGitHub,
  installShellFiles,
  ninja,
  rustPlatform,
  versionCheckHook
}:

rustPlatform.buildRustPackage (finalAttrs: {
  pname = "wefti";
  version = "0.3.1";

  src = fetchFromGitHub {
    owner = "wefti";
    repo = "wefti";
    tag = "v${finalAttrs.version}";
    hash = "sha256-6qYtL6pq6PZaCycw7KbI8PdgCFT882ptbN9i2SbWzxI=";
  };

  cargoHash = "sha256-2UwM/pHeA+CNAuEXEiQIudjAA23Au603EvX7y6Xdqwc=";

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

  nativeBuildInputs = [ installShellFiles ];
  nativeInstallCheckInputs = [
    ninja
    versionCheckHook
  ];

  # The workspace tests require the pinned CMake test binary and host compilers.
  doCheck = false;
  doInstallCheck = true;

  postInstall = ''
    libexec="$out/libexec/wefti"
    docs="$out/share/doc/wefti"

    mkdir -p "$libexec/bin" "$libexec/share" "$docs/third_party"
    mv "$out/bin/wefti" "$out/bin/wefti-verify" "$libexec/bin/"
    for tool in cmake ctest cpack ccmake wefti-lsp; do
      ln -s wefti "$libexec/bin/$tool"
    done
    for tool in wefti wefti-verify wefti-lsp; do
      ln -s "../libexec/wefti/bin/$tool" "$out/bin/$tool"
    done

    cp -R modules/cmake-4.5 "$libexec/share/"
    installManPage docs/man/wefti.1
    installShellCompletion --bash --name wefti completions/wefti.bash
    installShellCompletion --zsh --name _wefti completions/_wefti
    installShellCompletion --fish completions/wefti.fish
    install -Dm644 completions/wefti.ps1 "$out/share/wefti/completions/wefti.ps1"
    install -m644 LICENSE-MIT LICENSE-APACHE THIRD_PARTY_NOTICES.md "$docs/"
    cp -R third_party/licences "$docs/third_party/"
  '';

  postInstallCheck = ''
    project="$(mktemp -d)"
    cat > "$project/CMakeLists.txt" <<'EOF'
    cmake_minimum_required(VERSION 4.5)
    project(WeftiSmoke NONE)
    include(CMakePrintHelpers)
    add_custom_target(smoke ALL COMMAND ''${CMAKE_COMMAND} -E echo wefti)
    EOF
    "$out/bin/wefti" -S "$project" -B "$project/build" -G Ninja
    test -s "$project/build/build.ninja"
  '';

  meta = {
    description = "Rust implementation of CMake 4.5.1 for existing CMake projects";
    homepage = "https://github.com/wefti/wefti";
    changelog = "https://github.com/wefti/wefti/releases/tag/v${finalAttrs.version}";
    license = with lib.licenses; [
      mit
      asl20
      bsd3
    ];
    mainProgram = "wefti";
    platforms = [
      "aarch64-darwin"
      "aarch64-linux"
      "x86_64-linux"
    ];
  };
})
