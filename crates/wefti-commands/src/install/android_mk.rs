// SPDX-License-Identifier: MIT OR Apache-2.0

use wefti_base::{BString, path_lex::Lexical};
use wefti_eval::Cx;
use wefti_model::{InstallKind, InstallOptions};

use super::{
    Args, Result, common, ensure_export_set, fail, keyword, value, warn_absolute_destination,
};

pub(super) fn parse(
    cx: &mut Cx<'_>,
    args: &mut Args<'_>,
    options: &mut InstallOptions,
) -> Result<InstallKind> {
    const SIGNATURE: &[u8] = b"EXPORT_ANDROID_MK";
    let set = args.next_if(|token| !keyword(token)).unwrap_or_default();
    let mut file = b"".as_slice();
    let mut namespace = b"".as_slice();
    while let Some(key) = args.next() {
        match key {
            b"FILE" => file = args.next_if(|token| !keyword(token)).unwrap_or_default(),
            b"NAMESPACE" => {
                namespace = args.next_if(|token| !keyword(token)).unwrap_or_default();
            }
            b"EXPORT_LINK_INTERFACE_LIBRARIES"
            | b"OPTIONAL"
            | b"NAMELINK_ONLY"
            | b"NAMELINK_SKIP" => {}
            b"RENAME" | b"TYPE" | b"NAMELINK_COMPONENT" => {
                value(args, key)?;
            }
            _ if common(cx, SIGNATURE, options, key, args)? => {}
            _ => {
                return Err(fail(
                    [b"EXPORT_ANDROID_MK given unknown argument \"", key, b"\"."].concat(),
                ));
            }
        }
    }
    let Some(destination) = options.destination.as_ref().filter(|path| !path.is_empty()) else {
        return Err(fail("EXPORT_ANDROID_MK given no DESTINATION!"));
    };
    if Lexical::new(destination).absolute() {
        warn_absolute_destination(cx, destination);
    }
    let problem = if file.iter().any(|byte| matches!(byte, b':' | b'/' | b'\\')) {
        "The FILE argument may not contain a path.  Specify the path in the DESTINATION argument."
    } else if !file.is_empty() && !file.ends_with(b".mk") {
        "The FILE argument must specify a name ending in \".mk\"."
    } else {
        ensure_export_set(cx, set);
        return Ok(InstallKind::Export {
            set: set.into(),
            namespace: namespace.into(),
            file: Some(if file.is_empty() {
                BString::from("Android.mk")
            } else {
                file.into()
            }),
            cxx_modules_directory: None,
        });
    };
    Err(fail(format!(
        "EXPORT_ANDROID_MK given invalid export file name \"{}\".  {problem}",
        BString::from(file)
    )))
}
