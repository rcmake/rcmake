// SPDX-License-Identifier: MIT OR Apache-2.0

//! Native `wefti add` and `wefti remove` dependency commands (ADR-070).

#![forbid(unsafe_code)]

use std::sync::Arc;

use wefti_base::BString;
use wefti_host::{Host, Stream};

pub(crate) fn run_add(_argv0: Option<&BString>, _args: &[BString], host: Arc<dyn Host>) -> i32 {
    host.write_out(
        Stream::Stderr,
        b"wefti add: not available in this build yet\n",
    );
    2
}

pub(crate) fn run_remove(_argv0: Option<&BString>, _args: &[BString], host: Arc<dyn Host>) -> i32 {
    host.write_out(
        Stream::Stderr,
        b"wefti remove: not available in this build yet\n",
    );
    2
}
