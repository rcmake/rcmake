//! Structured inputs for the Ninja target and step keys.

use wefti_base::BString;
use wefti_diag::Backtrace;
use wefti_model::{BT, LinkItem, PropertyMap, Target, TargetOrigin, UsageField, UsageProps};

use crate::{BuildStep, CustomStep, Invocation, LinkResponse, LinkStep, ResponseSpan};

use super::DigestSink;

impl DigestSink {
    pub(super) fn optional_bytes(&mut self, value: Option<&[u8]>) {
        self.flag(value.is_some());
        if let Some(value) = value {
            self.bytes(value);
        }
    }

    pub(super) fn optional_string(&mut self, value: Option<&BString>) {
        self.optional_bytes(value.map(|value| value.as_slice()));
    }

    fn strings(&mut self, values: &[BString]) {
        self.u64(values.len() as u64);
        for value in values {
            self.bytes(value);
        }
    }

    pub(super) fn backtrace(&mut self, value: &Backtrace) {
        // Node identities can change between two runs of the same listfile.
        for frame in value.frames() {
            self.flag(true);
            self.bytes(&frame.file);
            self.u64(u64::from(frame.line));
            self.optional_bytes(frame.name.as_deref());
            self.u64(frame.kind as u64);
        }
        self.flag(false);
    }

    fn entry(&mut self, value: &BT<BString>) {
        self.bytes(&value.value);
        self.backtrace(&value.backtrace);
    }

    fn entries(&mut self, values: &[BT<BString>]) {
        self.u64(values.len() as u64);
        for value in values {
            self.entry(value);
        }
    }

    fn optional_entries(&mut self, values: Option<&[BT<BString>]>) {
        self.flag(values.is_some());
        if let Some(values) = values {
            self.entries(values);
        }
    }

    fn links(&mut self, links: Option<&[LinkItem]>) {
        self.flag(links.is_some());
        let Some(links) = links else { return };
        self.u64(links.len() as u64);
        for LinkItem {
            text,
            lookup_dir,
            opens_lookup_scope,
            closes_lookup_scope,
            scope,
        } in links
        {
            self.entry(text);
            self.u64(lookup_dir.index() as u64);
            self.flag(*opens_lookup_scope);
            self.flag(*closes_lookup_scope);
            self.u64(scope.map_or(0, |scope| 1 + scope as u64));
        }
    }

    pub(super) fn usage(&mut self, usage: &UsageProps, omit: &[UsageField]) {
        let UsageProps {
            fields,
            link_libraries,
            interface_link_libraries,
        } = usage;
        self.links(link_libraries.as_deref());
        self.links(interface_link_libraries.as_deref());
        for (field, values) in fields {
            if !omit.contains(field) {
                self.flag(true);
                self.u64(*field as u64);
                self.entries(values);
            }
        }
        self.flag(false);
    }

    pub(super) fn properties(
        &mut self,
        props: &PropertyMap,
        target: Option<&Target>,
        omit: impl Fn(&[u8]) -> bool,
    ) {
        for name in props.names() {
            if !omit(&name) {
                self.flag(true);
                self.bytes(&name);
                self.optional_string(props.get(&name));
                self.optional_entries(props.tracked_entries(&name));
                if let Some(target) = target {
                    self.backtrace(target.standard_origin(&name));
                }
            }
        }
        self.flag(false);
    }

    pub(super) fn target(
        &mut self,
        target: &Target,
        omit: &[UsageField],
        omit_prop: impl Fn(&[u8]) -> bool,
    ) {
        self.bytes(&target.name);
        self.u64(target.kind as u64);
        self.u64(match target.origin {
            TargetOrigin::Normal => 0,
            TargetOrigin::Imported(visibility) => 1 + visibility as u64,
        });
        self.u64(target.dir.index() as u64);
        self.backtrace(&target.backtrace);
        // PolicyMap holds two small bitsets. Its representation is already
        // compact and avoids a lookup for every policy.
        self.debug(&target.policies);
        self.entries(&target.sources);
        self.entries(&target.utility_deps);
        self.usage(&target.usage, omit);
        for property in [
            b"INTERFACE_LINK_LIBRARIES_DIRECT".as_slice(),
            b"INTERFACE_LINK_LIBRARIES_DIRECT_EXCLUDE",
        ] {
            self.optional_entries(target.direct_link_entries(property));
        }
        self.u64(target.file_sets.len() as u64);
        for id in &target.file_sets {
            self.u64(id.index() as u64);
        }
        self.u64(target.event_commands.len() as u64);
        for id in &target.event_commands {
            self.u64(id.index() as u64);
        }
        self.properties(&target.props, Some(target), omit_prop);
    }

    fn invocation(&mut self, invocation: &Invocation) {
        self.u64(invocation.argv().len() as u64);
        for arg in invocation.argv().iter() {
            self.bytes(arg);
        }
        self.bytes(&invocation.shell());
        self.optional_string(invocation.working_dir.as_ref());
        self.flag(invocation.link_response.is_some());
        if let Some(response) = invocation.link_response.as_deref() {
            let LinkResponse {
                flag,
                quoting,
                objects,
                libraries,
                spans,
                archive_batch,
            } = response;
            self.bytes(flag);
            self.u64(*quoting as u64);
            for setting in [objects, libraries] {
                self.u64(setting.map_or(0, |setting| 1 + u64::from(setting)));
            }
            self.flag(*archive_batch);
            self.u64(spans.len() as u64);
            for ResponseSpan { role, argv, shell } in spans {
                self.u64(*role as u64);
                for offset in [argv.start, argv.end, shell.start, shell.end] {
                    self.u64(offset as u64);
                }
            }
        }
    }

    fn invocations(&mut self, invocations: &[Invocation]) {
        self.u64(invocations.len() as u64);
        for invocation in invocations {
            self.invocation(invocation);
        }
    }

    pub(super) fn build_step(&mut self, step: &BuildStep) {
        match step {
            BuildStep::Compile {
                object,
                byproducts,
                source,
                compile_input,
                invocation,
                depfile,
                modmap,
                dyndep,
            } => {
                self.u64(0);
                self.bytes(object);
                self.bytes(source);
                self.strings(byproducts);
                for item in [compile_input, depfile, modmap, dyndep] {
                    self.optional_string(item.as_ref());
                }
                self.invocation(invocation);
            }
            BuildStep::Link {
                inputs,
                implicit_inputs,
                step:
                    LinkStep {
                        kind,
                        language,
                        fragments,
                        output,
                    },
                invocations,
            } => {
                self.u64(1);
                self.u64(*kind as u64);
                self.bytes(language);
                self.bytes(output);
                self.strings(inputs);
                self.strings(implicit_inputs);
                self.u64(fragments.len() as u64);
                for fragment in fragments {
                    self.u64(fragment.role as u64);
                    self.entry(&fragment.text);
                }
                self.invocations(invocations);
            }
            BuildStep::Custom(CustomStep {
                outputs,
                byproducts,
                depends,
                invocations,
                comment,
                depfile,
                uses_terminal,
                job_pool,
                symbolic,
                symbolic_outputs,
                target_dependencies,
            }) => {
                self.u64(2);
                for paths in [outputs, byproducts, depends, symbolic_outputs] {
                    self.strings(paths);
                }
                for item in [comment, depfile, job_pool] {
                    self.optional_string(item.as_ref());
                }
                self.flag(*uses_terminal);
                self.flag(*symbolic);
                self.invocations(invocations);
                self.u64(target_dependencies.len() as u64);
                for (target, config) in target_dependencies {
                    self.u64(target.index() as u64);
                    self.bytes(&config.0);
                }
            }
            BuildStep::Scan { .. } | BuildStep::Collate { .. } | BuildStep::DeviceLink { .. } => {
                // F3 refuses these steps. Keep a key for callers that inspect the graph.
                self.u64(3);
                self.debug(step);
            }
        }
    }
}
