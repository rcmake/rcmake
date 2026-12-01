# SPDX-License-Identifier: MIT OR Apache-2.0
#
# The build context has one directory for each platform, amd64/ and arm64/.
# Each directory holds an extracted Linux release archive.
#
# The Linux release binaries come from Ubuntu 24.04 and need symbols up to glibc 2.39.
# Thus the base must have Debian 13 or later. Debian 12 has only glibc 2.36.
FROM gcr.io/distroless/cc-debian13

# BuildKit sets TARGETARCH for each platform.
ARG TARGETARCH

# The release workflow adds the org.opencontainers.image.version label.
LABEL org.opencontainers.image.title="wefti" \
      org.opencontainers.image.description="Faster drop-in CMake 4.5.1 replacement in Rust. One image runs cmake, ctest, cpack, ccmake, and wefti-lsp." \
      org.opencontainers.image.url="https://wefti.github.io/wefti/" \
      org.opencontainers.image.source="https://github.com/wefti/wefti" \
      org.opencontainers.image.documentation="https://github.com/wefti/wefti/blob/main/docs/README.md" \
      org.opencontainers.image.licenses="(MIT OR Apache-2.0) AND BSD-3-Clause" \
      org.opencontainers.image.vendor="Wefti"

# bin/ holds wefti and the links cmake, ctest, cpack, ccmake, and wefti-lsp.
COPY ${TARGETARCH}/bin/ /usr/local/bin/
COPY ${TARGETARCH}/share/cmake-4.5/ /usr/local/share/cmake-4.5/
COPY ${TARGETARCH}/LICENSE-MIT ${TARGETARCH}/LICENSE-APACHE ${TARGETARCH}/THIRD_PARTY_NOTICES.md /usr/local/share/doc/wefti/
COPY ${TARGETARCH}/third_party/ /usr/local/share/doc/wefti/third_party/

WORKDIR /work
ENTRYPOINT ["/usr/local/bin/wefti"]
