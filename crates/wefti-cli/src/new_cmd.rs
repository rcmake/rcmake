// SPDX-License-Identifier: MIT OR Apache-2.0

//! Native `wefti new` and `wefti init` project scaffolding commands (ADR-070).

#![forbid(unsafe_code)]

use std::sync::Arc;

use wefti_base::BString;
use wefti_host::{Host, Stream};

pub(crate) fn run_new(_argv0: Option<&BString>, _args: &[BString], host: Arc<dyn Host>) -> i32 {
    host.write_out(
        Stream::Stderr,
        b"wefti new: not available in this build yet\n",
    );
    2
}

pub(crate) fn run_init(_argv0: Option<&BString>, _args: &[BString], host: Arc<dyn Host>) -> i32 {
    host.write_out(
        Stream::Stderr,
        b"wefti init: not available in this build yet\n",
    );
    2
}
