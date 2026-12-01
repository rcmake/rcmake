# Security policy

Wefti reads files that you may not trust. These include `CMakeLists.txt` scripts, cache files, presets, CPS and SBOM documents, binary headers, and compressed archives (`tar`, `gzip`, `bzip2`, `xz`, `zstd`, `zip`, `7z`). Security reports are welcome.

## Report a vulnerability

Please do not open a public issue. Send the report through [GitHub private vulnerability reporting](https://github.com/wefti/wefti/security/advisories/new).

Examples of a vulnerability are path traversal while extracting an archive, unbounded resource use, command injection, and a way around the `--hermetic` checks.

Include these details.

- A small reproducer, such as a `CMakeLists.txt` file, an archive, or a command line.
- The output of `wefti --version` or the commit SHA, and your operating system and CPU.
- What happened and what you expected.

## Protections

- 40 of the 41 workspace crates use `#![forbid(unsafe_code)]`. The one exception, `wefti-winproc`, allows `unsafe` only in the audited file `crates/wefti-winproc/src/ffi.rs` (ADR-056).
- Input that reaches Wefti produces an error instead of a crash. `wefti_base::Limits` caps recursion depth, variable expansion, loop counts, and file sizes.
- Archive extraction checks every member path and rejects directory traversal and symlink escapes.
- `scripts/install.sh` and `scripts/install.ps1` check the SHA-256 digest of each release archive before they install it.
- The language server evaluates your project in memory. It blocks external processes and keeps file writes in memory. The one file it writes to disk is `compile_commands.json` in the build directory, after you save.

## Debugger connection

`--debugger` starts a Debug Adapter Protocol (DAP) server for one IDE client. Wefti does not trust that client. It limits message sizes, JSON depth, breakpoint counts, and responses. If the client does not read a message for 30 seconds, the session ends.

On macOS and Linux, the server listens on an `AF_UNIX` socket at the `--debugger-pipe` path and removes the path after the client connects. The file permissions of the socket and its directory control who can connect.

On Windows, the server creates one named pipe with the CMake 4.5.1 settings (ADR-050).

- `first_pipe_instance(true)` stops the run if a pipe with that name already exists, so Wefti never shares a pipe that another process created first. It does not control which pipe the IDE opens.
- `max_instances(1)` allows only one client.
- `reject_remote_clients(true)` blocks clients on other computers.
- The pipe name must start with `\\.\pipe\` and have no NUL character.

The Windows pipe uses the default security descriptor, as CMake and libuv do. It gives full control to LocalSystem, administrators, and the creator owner, and read access to Everyone and the anonymous account. As a result, another local account can open the pipe for reading before your IDE connects. That account cannot send requests, but your IDE cannot connect either, and the run waits. A custom access list needs an `unsafe` Win32 call, so Wefti does not set one. Use a pipe name that other users cannot guess, as VS Code CMake Tools does.
