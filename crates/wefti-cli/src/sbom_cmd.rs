// SPDX-License-Identifier: MIT OR Apache-2.0

//! Native `wefti sbom` SPDX / CycloneDX bill-of-materials command (ADR-070).

#![forbid(unsafe_code)]

use std::sync::Arc;

use wefti_base::BString;
use wefti_host::{Host, Stream};

pub(crate) fn run(_argv0: Option<&BString>, _args: &[BString], host: Arc<dyn Host>) -> i32 {
    host.write_out(
        Stream::Stderr,
        b"wefti sbom: not available in this build yet\n",
    );
    2
}
