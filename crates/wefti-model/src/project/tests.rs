use wefti_diag::PolicyMap;

use super::*;
use crate::{
    AppendMode, ImportedVisibility, PropOrigin, PropScope, TargetKind, TargetOrigin, UsageField,
};

fn origin(bt: &Backtrace) -> PropOrigin<'_> {
    PropOrigin {
        dir: DirId::ROOT,
        backtrace: bt,
    }
}

fn target(name: &str, dir: DirId, origin: TargetOrigin) -> Target {
    Target::new(
        name.into(),
        TargetKind::StaticLibrary,
        origin,
        dir,
        Backtrace::default(),
        PolicyMap::default(),
    )
}

#[test]
fn ancestors_follow_decreasing_parent_indices_and_stop_at_a_cycle() {
    let mut model = ProjectModel::default();
    let child = model
        .add_directory(
            DirId::ROOT,
            "/s/c".into(),
            "/b/c".into(),
            Backtrace::default(),
        )
        .unwrap();
    let grandchild = model
        .add_directory(
            child,
            "/s/c/g".into(),
            "/b/c/g".into(),
            Backtrace::default(),
        )
        .unwrap();
    for (id, directory) in model.dirs() {
        if let Some(parent) = directory.parent {
            assert!(parent.index() < id.index());
        }
    }
    assert!(
        model
            .ancestors(grandchild)
            .eq([grandchild, child, DirId::ROOT])
    );

    model.dir_mut(child).parent = Some(grandchild);
    assert!(model.ancestors(grandchild).eq([grandchild, child]));
}

#[test]
fn local_imported_targets_are_scoped_to_directory_and_later_children() {
    let mut model = ProjectModel::default();
    let early = model
        .add_directory(
            DirId::ROOT,
            "/s/early".into(),
            "/b/early".into(),
            Backtrace::default(),
        )
        .unwrap();
    let local = TargetOrigin::Imported(ImportedVisibility::Local);
    let imp = model.add_target(target("imp", DirId::ROOT, local)).unwrap();
    model.add_alias(DirId::ROOT, "ns::imp".into(), imp).unwrap();
    let late = model
        .add_directory(
            DirId::ROOT,
            "/s/late".into(),
            "/b/late".into(),
            Backtrace::default(),
        )
        .unwrap();
    assert_eq!(model.find_target(DirId::ROOT, b"ns::imp"), Some(imp));
    assert_eq!(model.find_target(late, b"imp"), Some(imp));
    assert_eq!(model.find_target(early, b"imp"), None);

    model.set_imported_global(imp).unwrap();
    assert_eq!(model.find_target(early, b"imp"), Some(imp));

    let normal = model
        .add_target(target("lib", late, TargetOrigin::Normal))
        .unwrap();
    assert_eq!(model.find_target(early, b"lib"), Some(normal));
    assert_eq!(
        model.add_target(target("lib", DirId::ROOT, TargetOrigin::Normal)),
        Err(ModelError::DuplicateTarget(normal))
    );
    assert_eq!(
        model.get_prop(&PropScope::Directory(late), b"BUILDSYSTEM_TARGETS"),
        Some("lib".into())
    );
    assert_eq!(
        model.get_prop(&PropScope::Directory(DirId::ROOT), b"SUBDIRECTORIES"),
        Some("/s/early;/s/late".into())
    );
}

#[test]
fn new_directory_copies_only_initialize_from_parent_state() {
    let bt = Backtrace::default();
    let mut model = ProjectModel::default();
    let root = PropScope::Directory(DirId::ROOT);
    for (name, value) in [
        ("LABELS", "l"),
        ("OTHER", "o"),
        ("INCLUDE_DIRECTORIES", "/i"),
    ] {
        model
            .set_prop(&root, name.as_bytes(), Some(value.into()), origin(&bt))
            .unwrap();
    }
    let child = model
        .add_directory(DirId::ROOT, "/s/c".into(), "/b/c".into(), bt.clone())
        .unwrap();
    let child = PropScope::Directory(child);
    assert_eq!(model.get_prop(&child, b"LABELS"), Some("l".into()));
    assert_eq!(model.get_prop(&child, b"OTHER"), None);
    assert_eq!(
        model.get_prop(&child, b"INCLUDE_DIRECTORIES"),
        Some("/i".into())
    );
    assert_eq!(
        model.get_prop(&child, b"PARENT_DIRECTORY"),
        Some(BString::default())
    );
}

#[test]
fn inherited_lookup_stops_at_explicit_empty_value() {
    let bt = Backtrace::default();
    let mut model = ProjectModel::default();
    let child = model
        .add_directory(DirId::ROOT, "/s/c".into(), "/b/c".into(), bt.clone())
        .unwrap();
    let t = model
        .add_target(target("t", child, TargetOrigin::Normal))
        .unwrap();
    model
        .set_prop(&PropScope::Global, b"P", Some("global".into()), origin(&bt))
        .unwrap();
    assert_eq!(
        model.get_prop_inherited(&PropScope::Target(t), b"P"),
        Some("global".into())
    );
    model
        .set_prop(
            &PropScope::Directory(DirId::ROOT),
            b"P",
            Some("root".into()),
            origin(&bt),
        )
        .unwrap();
    assert_eq!(
        model.get_prop_inherited(&PropScope::Target(t), b"P"),
        Some("root".into())
    );
    model
        .set_prop(
            &PropScope::Directory(child),
            b"P",
            Some(BString::default()),
            origin(&bt),
        )
        .unwrap();
    assert_eq!(
        model.get_prop_inherited(&PropScope::Target(t), b"P"),
        Some(BString::default())
    );
    assert_eq!(model.get_prop(&PropScope::Target(t), b"P"), None);
}

#[test]
fn usage_properties_keep_one_entry_per_append() {
    let bt = Backtrace::default();
    let mut model = ProjectModel::default();
    let t = model
        .add_target(target("t", DirId::ROOT, TargetOrigin::Normal))
        .unwrap();
    let scope = PropScope::Target(t);
    for value in ["a", "", "b"] {
        model
            .append_prop(
                &scope,
                b"INCLUDE_DIRECTORIES",
                value.as_bytes(),
                AppendMode::List,
                origin(&bt),
            )
            .unwrap();
    }
    model
        .append_prop(
            &scope,
            b"LINK_LIBRARIES",
            b"m",
            AppendMode::List,
            origin(&bt),
        )
        .unwrap();
    let target = model.target(t).unwrap();
    assert_eq!(
        target.usage.entries(UsageField::IncludeDirectories).len(),
        2
    );
    assert_eq!(
        model.get_prop(&scope, b"INCLUDE_DIRECTORIES"),
        Some("a;b".into())
    );
    assert_eq!(model.get_prop(&scope, b"LINK_LIBRARIES"), Some("m".into()));
    assert_eq!(
        model.get_prop(&scope, b"TYPE"),
        Some("STATIC_LIBRARY".into())
    );
    assert_eq!(
        model.set_prop(&scope, b"NAME", Some("x".into()), origin(&bt)),
        Err(ModelError::ReadOnly)
    );
    model
        .append_prop(
            &scope,
            b"COMPILE_FLAGS",
            b"-a",
            AppendMode::String,
            origin(&bt),
        )
        .unwrap();
    model
        .append_prop(
            &scope,
            b"COMPILE_FLAGS",
            b" -b",
            AppendMode::String,
            origin(&bt),
        )
        .unwrap();
    assert_eq!(
        model.get_prop(&scope, b"COMPILE_FLAGS"),
        Some("-a -b".into())
    );
}

fn test_entry(name: &str, kind: crate::TestKind) -> TestEntry {
    TestEntry {
        name: name.into(),
        dir: DirId::ROOT,
        backtrace: Backtrace::default(),
        command: vec!["run".into()],
        configurations: Vec::new(),
        working_directory: None,
        command_expand_lists: false,
        old_style: false,
        policies: Default::default(),
        props: crate::PropertyMap::default(),
        build_depends: Vec::new(),
        kind,
    }
}

#[test]
fn file_set_properties_are_scoped_and_inherit_from_the_target() {
    let bt = Backtrace::default();
    let mut model = ProjectModel::default();
    let lib = model
        .add_target(target("lib", DirId::ROOT, TargetOrigin::Normal))
        .unwrap();
    let set = model
        .add_file_set(FileSet {
            target: lib,
            name: "SOURCES".into(),
            kind: crate::FileSetKind::Sources,
            scope: crate::UsageScope::Private,
            base_dirs: Vec::new(),
            files: Vec::new(),
            props: crate::PropertyMap::default(),
        })
        .unwrap();
    let scope = PropScope::FileSet(set);
    model
        .set_prop(&scope, b"LANGUAGE", Some("CXX".into()), origin(&bt))
        .unwrap();
    assert_eq!(model.get_prop(&scope, b"LANGUAGE"), Some("CXX".into()));
    assert_eq!(model.get_prop(&PropScope::Target(lib), b"LANGUAGE"), None);
    model
        .set_prop(
            &PropScope::Target(lib),
            b"FOLDER",
            Some("f".into()),
            origin(&bt),
        )
        .unwrap();
    assert_eq!(
        model.get_prop_inherited(&scope, b"FOLDER"),
        Some("f".into())
    );
    model
        .set_prop(&scope, b"LANGUAGE", None, origin(&bt))
        .unwrap();
    assert_eq!(model.get_prop(&scope, b"LANGUAGE"), None);
}

#[test]
fn discovery_entries_skip_name_lookup_but_keep_call_order() {
    let mut model = ProjectModel::default();
    let spec = crate::TestKind::Discover(Box::default());
    let first = model
        .add_test(test_entry("a", crate::TestKind::Single))
        .unwrap();
    let discover = model.add_test(test_entry("", spec.clone())).unwrap();
    let again = model.add_test(test_entry("", spec)).unwrap();
    let last = model
        .add_test(test_entry("b", crate::TestKind::Single))
        .unwrap();
    assert_eq!(model.find_test(DirId::ROOT, b""), None);
    assert_eq!(model.dir(DirId::ROOT).discoveries, vec![discover, again]);
    assert_eq!(
        model.get_prop(&PropScope::Directory(DirId::ROOT), b"TESTS"),
        Some("a;b".into())
    );
    let order: Vec<_> = model.dir_tests(DirId::ROOT).map(|(id, _)| id).collect();
    assert_eq!(order, vec![first, discover, again, last]);
}

#[test]
fn install_components_default_to_unspecified_and_sort() {
    let mut model = ProjectModel::default();
    assert!(model.install_components().is_empty());
    for component in [Some("dev"), None, Some("dev")] {
        model.add_install(InstallRule {
            dir: DirId::ROOT,
            backtrace: Backtrace::default(),
            kind: crate::InstallKind::Code("x".into()),
            options: crate::InstallOptions {
                component: component.map(BString::from),
                ..crate::InstallOptions::default()
            },
        });
    }
    let names: Vec<_> = model.install_components().into_iter().collect();
    assert_eq!(names, vec![BString::from("Unspecified"), "dev".into()]);
}

#[test]
fn empty_source_entries_keep_interface_targets_in_the_build_system() {
    let mut model = ProjectModel::default();
    let mut interface = target("interface", DirId::ROOT, TargetOrigin::Normal);
    interface.kind = TargetKind::InterfaceLibrary;
    let id = model.add_target(interface).unwrap();
    let scope = PropScope::Target(id);
    let backtrace = Backtrace::default();
    let origin = origin(&backtrace);
    assert!(!model.is_in_build_system(model.target(id).unwrap()));
    assert_eq!(model.get_prop(&scope, b"SOURCES"), None);

    model
        .append_prop(&scope, b"SOURCES", b"", AppendMode::List, origin)
        .unwrap();
    assert!(model.is_in_build_system(model.target(id).unwrap()));
    assert_eq!(model.get_prop(&scope, b"SOURCES"), Some("".into()));

    model
        .append_prop(&scope, b"SOURCES", b"main.c", AppendMode::String, origin)
        .unwrap();
    assert_eq!(model.get_prop(&scope, b"SOURCES"), Some("main.c".into()));

    model.set_prop(&scope, b"SOURCES", None, origin).unwrap();
    assert!(!model.is_in_build_system(model.target(id).unwrap()));
}

#[test]
fn serialized_link_scopes_survive_property_round_trip() {
    let mut model = ProjectModel::default();
    let backtrace = Backtrace::default();
    let child = model
        .add_directory(
            DirId::ROOT,
            "/src/sub".into(),
            "/bin/sub".into(),
            backtrace.clone(),
        )
        .unwrap();
    let id = model
        .add_target(target("main", DirId::ROOT, TargetOrigin::Normal))
        .unwrap();
    let value = b"::@(0x1);$<1:a;b>;;::@;::@(0xdeadbeef);outside";
    let scope = PropScope::Target(id);
    let name = b"INTERFACE_LINK_LIBRARIES";
    model
        .set_prop(
            &scope,
            name,
            Some(value.as_slice().into()),
            origin(&backtrace),
        )
        .unwrap();
    model
        .append_prop(
            &scope,
            name,
            b"suffix",
            AppendMode::String,
            origin(&backtrace),
        )
        .unwrap();
    assert_eq!(
        model.get_prop(&scope, name),
        Some([value.as_slice(), b";suffix"].concat().into()),
    );
    let items = model
        .target(id)
        .unwrap()
        .usage
        .interface_link_libraries
        .as_deref()
        .unwrap();
    assert!(items[0].opens_lookup_scope);
    assert_eq!(items[1].lookup_dir, child);
    assert_eq!(items[1].text.value, "$<1:a;b>");
    assert!(items[3].closes_lookup_scope);
    assert_eq!(items[4].lookup_dir, DirId::ROOT);
    assert_eq!(items[4].text.value, "::@(0xdeadbeef)");
}

#[test]
fn direct_link_properties_keep_the_origin_of_each_write() {
    use wefti_diag::{Frame, FrameKind};

    let mut model = ProjectModel::default();
    let id = model
        .add_target(target("main", DirId::ROOT, TargetOrigin::Normal))
        .unwrap();
    let scope = PropScope::Target(id);
    let name = b"INTERFACE_LINK_LIBRARIES_DIRECT_EXCLUDE";
    let write = |line| {
        Backtrace::default().push(Frame {
            file: b"write.cmake".as_slice().into(),
            line,
            name: Some(b"set_property".as_slice().into()),
            kind: FrameKind::Command,
        })
    };
    let first = write(1);
    let second = write(2);
    model
        .set_prop(&scope, name, Some("a".into()), origin(&first))
        .unwrap();
    model
        .set_prop(&scope, name, Some("b".into()), origin(&second))
        .unwrap();
    model
        .append_prop(&scope, name, b"c", AppendMode::List, origin(&first))
        .unwrap();
    model
        .append_prop(&scope, name, b"d", AppendMode::String, origin(&second))
        .unwrap();
    assert_eq!(model.get_prop(&scope, name), Some("b;c;d".into()));
    let entries = model.target(id).unwrap().direct_link_entries(name).unwrap();
    let origins: Vec<_> = entries
        .iter()
        .map(|entry| entry.backtrace.top().unwrap().line)
        .collect();
    assert_eq!(origins, [2, 1, 2]);
    model.set_prop(&scope, name, None, origin(&first)).unwrap();
    assert!(
        model
            .target(id)
            .unwrap()
            .direct_link_entries(name)
            .is_none()
    );
}

#[test]
fn source_and_file_set_tracked_properties_follow_all_write_modes() {
    use wefti_diag::{Frame, FrameKind};

    let write = |line| {
        Backtrace::default().push(Frame {
            file: b"CMakeLists.txt".as_slice().into(),
            line,
            name: Some(b"set_property".as_slice().into()),
            kind: FrameKind::Command,
        })
    };
    let bt1 = write(10);
    let bt2 = write(20);
    let bt3 = write(30);

    let mut model = ProjectModel::default();
    let src_scope = PropScope::Source {
        dir: DirId::ROOT,
        path: "main.c".into(),
    };
    model
        .set_prop(
            &src_scope,
            b"COMPILE_OPTIONS",
            Some("-Wa;-Wb".into()),
            origin(&bt1),
        )
        .unwrap();
    model
        .append_prop(
            &src_scope,
            b"COMPILE_OPTIONS",
            b"-Wc",
            AppendMode::List,
            origin(&bt2),
        )
        .unwrap();
    model
        .append_prop(
            &src_scope,
            b"COMPILE_OPTIONS",
            b"-Wd",
            AppendMode::String,
            origin(&bt3),
        )
        .unwrap();
    assert_eq!(
        model.get_prop(&src_scope, b"COMPILE_OPTIONS"),
        Some("-Wa;-Wb;-Wc;-Wd".into())
    );
    let tracked = model
        .dir(DirId::ROOT)
        .source_props
        .get(b"main.c".as_slice())
        .unwrap()
        .tracked_entries(b"COMPILE_OPTIONS")
        .unwrap();
    assert_eq!(
        tracked
            .iter()
            .map(|entry| (entry.value.as_slice(), entry.backtrace.top().unwrap().line))
            .collect::<Vec<_>>(),
        vec![
            (b"-Wa;-Wb".as_slice(), 10),
            (b"-Wc".as_slice(), 20),
            (b"-Wd".as_slice(), 30)
        ]
    );

    model
        .set_prop(&src_scope, b"COMPILE_OPTIONS", None, origin(&bt1))
        .unwrap();
    assert!(
        model
            .dir(DirId::ROOT)
            .source_props
            .get(b"main.c".as_slice())
            .unwrap()
            .tracked_entries(b"COMPILE_OPTIONS")
            .is_none()
    );

    let lib = model
        .add_target(target("lib", DirId::ROOT, TargetOrigin::Normal))
        .unwrap();
    let set = model
        .add_file_set(FileSet {
            target: lib,
            name: "s".into(),
            kind: crate::FileSetKind::Sources,
            scope: crate::UsageScope::Public,
            base_dirs: Vec::new(),
            files: Vec::new(),
            props: crate::PropertyMap::default(),
        })
        .unwrap();
    let fs_scope = PropScope::FileSet(set);
    model
        .append_prop(
            &fs_scope,
            b"INTERFACE_COMPILE_DEFINITIONS",
            b"FOO=1",
            AppendMode::String,
            origin(&bt1),
        )
        .unwrap();
    model
        .append_prop(
            &fs_scope,
            b"INTERFACE_COMPILE_DEFINITIONS",
            b"BAR=2",
            AppendMode::List,
            origin(&bt2),
        )
        .unwrap();
    let fs_tracked = model
        .file_set(set)
        .unwrap()
        .props
        .tracked_entries(b"INTERFACE_COMPILE_DEFINITIONS")
        .unwrap();
    assert_eq!(
        fs_tracked
            .iter()
            .map(|entry| (entry.value.as_slice(), entry.backtrace.top().unwrap().line))
            .collect::<Vec<_>>(),
        vec![(b"FOO=1".as_slice(), 10), (b"BAR=2".as_slice(), 20)]
    );
    model
        .file_set_mut(set)
        .unwrap()
        .props
        .set("INTERFACE_COMPILE_DEFINITIONS".into(), "RAW".into());
    assert!(
        model
            .file_set(set)
            .unwrap()
            .props
            .tracked_entries(b"INTERFACE_COMPILE_DEFINITIONS")
            .is_none()
    );
}

mod cross_directory_replace {
    use wefti_diag::{Frame, FrameKind};

    use super::*;

    fn call(file: &[u8], line: u32, name: &[u8]) -> Backtrace {
        Backtrace::default().push(Frame {
            file: file.into(),
            line,
            name: Some(name.into()),
            kind: FrameKind::Command,
        })
    }

    /// Return the (file, line) of the top frame of each entry of `field`.
    fn tops(model: &ProjectModel, id: crate::TargetId, field: UsageField) -> Vec<(String, u32)> {
        model
            .target(id)
            .map(|target| {
                target
                    .usage
                    .entries(field)
                    .iter()
                    .filter_map(|entry| entry.backtrace.top())
                    .map(|frame| {
                        (
                            String::from_utf8_lossy(&frame.file).into_owned(),
                            frame.line,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn caller(dir: DirId, bt: &Backtrace) -> PropOrigin<'_> {
        PropOrigin { dir, backtrace: bt }
    }

    #[test]
    fn replacing_a_property_of_a_finished_directory_records_its_listfile_node() {
        let mut model = ProjectModel::default();
        let add = call(b"/s/CMakeLists.txt", 3, b"add_subdirectory");
        let child = model
            .add_directory(DirId::ROOT, "/s/a".into(), "/b/a".into(), add)
            .unwrap();
        let id = model
            .add_target(target("s", child, TargetOrigin::Normal))
            .unwrap();
        let scope = PropScope::Target(id);
        let set = call(b"/s/CMakeLists.txt", 8, b"set_property");
        model
            .set_prop(
                &scope,
                b"COMPILE_DEFINITIONS",
                Some("D".into()),
                caller(DirId::ROOT, &set),
            )
            .unwrap();
        model
            .set_prop(
                &scope,
                b"LINK_LIBRARIES",
                Some("x".into()),
                caller(DirId::ROOT, &set),
            )
            .unwrap();
        let file_only = vec![("/s/a/CMakeLists.txt".to_string(), 0)];
        assert_eq!(tops(&model, id, UsageField::CompileDefinitions), file_only);
        let link = model
            .target(id)
            .and_then(|t| t.usage.link_libraries.as_ref());
        let link_top = link
            .and_then(|items| items.first())
            .and_then(|item| item.text.backtrace.top())
            .map(|frame| (frame.line, frame.name.is_none()));
        assert_eq!(link_top, Some((0, true)));
    }

    #[test]
    fn append_and_same_directory_writes_keep_the_caller_backtrace() {
        let mut model = ProjectModel::default();
        let add = call(b"/s/CMakeLists.txt", 3, b"add_subdirectory");
        let child = model
            .add_directory(DirId::ROOT, "/s/a".into(), "/b/a".into(), add)
            .unwrap();
        let id = model
            .add_target(target("s", child, TargetOrigin::Normal))
            .unwrap();
        let scope = PropScope::Target(id);
        let own = call(b"/s/a/CMakeLists.txt", 2, b"set_property");
        let outer = call(b"/s/CMakeLists.txt", 9, b"set_property");
        model
            .set_prop(
                &scope,
                b"COMPILE_DEFINITIONS",
                Some("A".into()),
                caller(child, &own),
            )
            .unwrap();
        model
            .append_prop(
                &scope,
                b"COMPILE_DEFINITIONS",
                b"B",
                AppendMode::List,
                caller(DirId::ROOT, &outer),
            )
            .unwrap();
        assert_eq!(
            tops(&model, id, UsageField::CompileDefinitions),
            [
                ("/s/a/CMakeLists.txt".to_string(), 2),
                ("/s/CMakeLists.txt".to_string(), 9)
            ]
        );
    }

    #[test]
    fn replacing_a_property_of_a_running_ancestor_records_the_child_creation_backtrace() {
        let mut model = ProjectModel::default();
        let in_g = Backtrace::default()
            .push(Frame {
                file: b"/s/CMakeLists.txt".as_slice().into(),
                line: 10,
                name: Some(b"g".as_slice().into()),
                kind: FrameKind::Command,
            })
            .push(Frame {
                file: b"/s/CMakeLists.txt".as_slice().into(),
                line: 8,
                name: Some(b"add_subdirectory".as_slice().into()),
                kind: FrameKind::Command,
            });
        let b = model
            .add_directory(DirId::ROOT, "/s/b".into(), "/b/b".into(), in_g.clone())
            .unwrap();
        let c_add = call(b"/s/b/CMakeLists.txt", 1, b"add_subdirectory");
        let c = model
            .add_directory(b, "/s/b/c".into(), "/b/b/c".into(), c_add)
            .unwrap();
        let top = model
            .add_target(target("top", DirId::ROOT, TargetOrigin::Normal))
            .unwrap();
        let set = call(b"/s/b/c/CMakeLists.txt", 1, b"set_target_properties");
        model
            .set_prop(
                &PropScope::Target(top),
                b"COMPILE_DEFINITIONS",
                Some("UP".into()),
                caller(c, &set),
            )
            .unwrap();
        let entries = model
            .target(top)
            .map(|target| {
                target
                    .usage
                    .entries(UsageField::CompileDefinitions)
                    .to_vec()
            })
            .unwrap_or_default();
        assert_eq!(entries.len(), 1);
        assert!(entries.iter().all(|entry| entry.backtrace.same_call(&in_g)));
    }

    #[test]
    fn language_standard_origin_keeps_the_caller_backtrace() {
        let mut model = ProjectModel::default();
        let child = model
            .add_directory(
                DirId::ROOT,
                "/s/a".into(),
                "/b/a".into(),
                Backtrace::default(),
            )
            .unwrap();
        let id = model
            .add_target(target("s", child, TargetOrigin::Normal))
            .unwrap();
        let set = call(b"/s/CMakeLists.txt", 8, b"set_property");
        model
            .set_prop(
                &PropScope::Target(id),
                b"C_STANDARD",
                Some("11".into()),
                caller(DirId::ROOT, &set),
            )
            .unwrap();
        let line = model
            .target(id)
            .and_then(|target| target.standard_origin(b"C_STANDARD").top().map(|f| f.line));
        assert_eq!(line, Some(8));
    }
}
