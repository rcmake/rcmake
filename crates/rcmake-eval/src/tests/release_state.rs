//! Tests for [`Interp::release_evaluation_state`].

use super::new_interp;
use crate::{Interp, RunMode};
use rcmake_base::BString;
use rcmake_model::{CacheType, DirId};
use std::path::Path;
use std::sync::Arc;

const LISTS: &str = concat!(
    "function(f)\n",
    "  set(FROM_F 1 PARENT_SCOPE)\n",
    "endfunction()\n",
    "f()\n",
    "set(KEEP yes)\n",
);

/// Configure [`LISTS`], with `UNUSED_DEF` as a tracked variable.
fn configured() -> Interp {
    let (mut interp, _host) =
        new_interp(&[("/work/src/CMakeLists.txt", LISTS)], RunMode::Configure);
    interp.track_variable_reads([BString::from("UNUSED_DEF")]);
    let outcome = interp.run_configure(Path::new("/work/src"), Path::new("/work/build"), &[]);
    assert_eq!(outcome.exit_code, 0);
    interp
}

fn source_texts(interp: &Interp) -> Vec<(BString, usize)> {
    interp
        .diagnostic_sources()
        .files()
        .iter()
        .map(|file| (file.path.clone(), file.text.len()))
        .collect()
}

#[test]
fn release_frees_evaluator_state_and_keeps_generate_inputs()
-> Result<(), Box<dyn std::error::Error>> {
    let mut interp = configured();
    interp
        .cx()
        .write_cache(b"C", "v".into(), CacheType::String, b"");
    let shared = interp.parse_cache.clone().ok_or("missing parse cache")?;
    let regex = interp.regex_cache.get_or_compile(b"a+")?;
    let before = source_texts(&interp);
    assert!(before.iter().any(|(_, len)| *len > 0));
    let diag = *interp.cx().diag_state();
    let unread: Vec<Vec<u8>> = interp.unread_variables().map(<[u8]>::to_vec).collect();
    assert!(interp.lookup_command(b"f").is_some());

    interp.release_evaluation_state(false);

    assert!(interp.parse_cache.is_none());
    assert_eq!(
        Arc::strong_count(&shared),
        1,
        "the parse cache handle is gone"
    );
    assert_eq!(Arc::strong_count(&regex), 1, "the regex cache is empty");
    assert!(
        interp.lookup_command(b"f").is_none(),
        "user commands are gone"
    );
    assert!(
        interp.lookup_command(b"set").is_some(),
        "built-in commands stay"
    );
    let after = source_texts(&interp);
    assert_eq!(
        after.iter().map(|(path, _)| path).collect::<Vec<_>>(),
        before.iter().map(|(path, _)| path).collect::<Vec<_>>(),
        "each source keeps its identifier"
    );
    assert!(
        after.iter().all(|(_, len)| *len == 0),
        "source texts are gone"
    );
    let mut cx = interp.cx();
    assert_eq!(cx.var(b"KEEP"), Some("yes".into()));
    assert_eq!(cx.var(b"FROM_F"), Some("1".into()));
    assert_eq!(
        cx.cache().get(b"C").map(|entry| entry.value.clone()),
        Some("v".into())
    );
    assert_eq!(*cx.diag_state(), diag);
    assert_eq!(
        cx.project().dir(DirId::ROOT).source_dir.as_slice(),
        b"/work/src"
    );
    let unread_after: Vec<Vec<u8>> = interp.unread_variables().map(<[u8]>::to_vec).collect();
    assert_eq!(unread_after, unread);
    // A later evaluation still works without the caches.
    assert!(interp.regex_cache.get_or_compile(b"a+").is_ok());
    Ok(())
}

#[test]
fn release_keeps_source_texts_on_request() {
    let mut interp = configured();
    let before = source_texts(&interp);
    interp.release_evaluation_state(true);
    assert_eq!(source_texts(&interp), before);
    assert!(interp.lookup_command(b"f").is_none());
}
