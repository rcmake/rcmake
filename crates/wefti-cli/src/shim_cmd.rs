// SPDX-License-Identifier: MIT OR Apache-2.0

//! `wefti shim enable | disable | status` native subcommand.

use wefti_base::BString;
use wefti_host::{Host, Stream};

pub(crate) fn run(_argv0: Option<&BString>, _args: &[BString], host: &dyn Host) -> i32 {
    host.write_out(
        Stream::Stderr,
        b"wefti shim is not yet initialized in this build.\n",
    );
    1
}
