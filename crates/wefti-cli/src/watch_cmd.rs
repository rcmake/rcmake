// SPDX-License-Identifier: MIT OR Apache-2.0

//! `wefti watch` native subcommand.

use std::sync::Arc;

use wefti_base::BString;
use wefti_host::{Host, Stream};

pub(crate) fn run(_argv0: Option<&BString>, _args: &[BString], host: Arc<dyn Host>) -> i32 {
    host.write_out(
        Stream::Stderr,
        b"wefti watch is not yet initialized in this build.\n",
    );
    1
}
