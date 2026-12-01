use wefti_base::{BString, hash::HashAlgo, shell::quote};
use wefti_gen_common::{GenError, link_response};
use wefti_host::{Host, path};
use wefti_resolve::{BuildStep, Invocation, ResponseQuoting, ResponseRole};

use super::{Graph, StepNodes, plan::EdgePlan};
use crate::{
    generation_error,
    response::{input_lines_rule, response_rule},
    write_if_changed,
};

pub(super) struct LinkCommand {
    command: BString,
    files: Vec<BString>,
    native_response: Option<(BString, BString)>,
    target_response: Option<TargetResponse>,
}

/// The response file of a target link edge in the form of CMake: the explicit
/// inputs, then the link libraries.
struct TargetResponse {
    file: BString,
    /// The nodes of the objects that left the command line.
    objects: Vec<BString>,
    /// The command text of those objects.
    object_text: BString,
    /// `<LINK_PATH> <LINK_LIBRARIES>` with its leading separator, or empty if the
    /// libraries stay on the command line.
    libraries: BString,
}

impl LinkCommand {
    pub(super) fn bind(&self, plan: &mut EdgePlan) {
        plan.bind(b"COMMAND", self.command.clone());
        plan.implicit_inputs.extend(self.files.iter().cloned());
        if let Some((file, contents)) = &self.native_response
            && let Some(rule) = response_rule(&plan.rule)
        {
            plan.rule = std::borrow::Cow::Borrowed(rule);
            plan.bind(b"RSP_FILE", file.clone());
            plan.bind(b"RSP_ARGS", contents.clone());
        }
        if let Some(response) = &self.target_response {
            let file = response.file.clone();
            if let Some(rule) =
                input_lines_rule(&plan.rule).filter(|_| plan.inputs == response.objects)
            {
                plan.bind_response(Some(rule), file, response.libraries.clone());
            } else {
                let contents = [response.object_text.as_slice(), &response.libraries].concat();
                plan.bind_response(response_rule(&plan.rule), file, contents.into());
            }
        }
    }
}

impl Graph<'_> {
    pub(super) fn prepared_link(&self, nodes: &StepNodes<'_>) -> Option<&LinkCommand> {
        self.link_commands.get(nodes.outputs.first()?)
    }

    pub(super) fn prepare_link_commands(&mut self, host: &dyn Host) -> Result<(), GenError> {
        for (step_index, (step, nodes)) in self.input.steps.iter().zip(&self.steps).enumerate() {
            let Some(output) = nodes.outputs.first() else {
                continue;
            };
            let swift = matches!(step, BuildStep::Link { step, .. } if step.language == b"Swift");
            let (raw, invocations, custom) = match step {
                BuildStep::Link {
                    step, invocations, ..
                } => {
                    let invocations = self
                        .exe_symlinks
                        .get(&step_index)
                        .and_then(|sym| invocations.get(..sym.split_at))
                        .unwrap_or(invocations.as_slice());
                    (&step.output, invocations, false)
                }
                BuildStep::Custom(step)
                    if step
                        .invocations
                        .iter()
                        .any(|invocation| invocation.link_response.is_some()) =>
                {
                    (output, step.invocations.as_slice(), !nodes.link)
                }
                _ => continue,
            };
            // Only a target link edge gets the CMake response-file name.
            let owner = matches!(step, BuildStep::Link { .. })
                .then(|| self.step_owner.get(&step_index))
                .flatten()
                .and_then(|&owner| self.input.targets.get(owner))
                .map(|target| target.name.as_slice());
            let ordinary = self.link_command_line(invocations, custom);
            let dir = self.target_dir_for_output(raw);
            if !self.use_response(dir, &ordinary) {
                continue;
            }
            // Swift targets have their own response-file rules.
            if let Some(target) = owner.filter(|_| !self.commands.windows() && !custom && !swift)
                && let Some(link) = self.target_link_response(invocations, target)
            {
                self.link_commands.insert(output.clone(), link);
                continue;
            }
            let mut revised = invocations.to_vec();
            let mut files = Vec::new();
            for (index, (invocation, revised)) in invocations.iter().zip(&mut revised).enumerate() {
                if invocation
                    .link_response
                    .as_ref()
                    .is_some_and(|response| response.archive_batch)
                    && !self.force_response(dir)
                    && !self.command_exceeds_budget(
                        &self.command_line(std::slice::from_ref(invocation), custom),
                    )
                {
                    continue;
                }
                let select = |_, _, setting: Option<bool>| setting.unwrap_or(true);
                let rewritten = match owner {
                    Some(target) => link_response::rewrite_for_target(
                        invocation,
                        (target, self.config, files.len()),
                        self.build_dir,
                        select,
                    ),
                    None => link_response::rewrite(
                        invocation,
                        (raw, &self.input.config.0, index),
                        self.build_dir,
                        select,
                    ),
                };
                if let Some((invocation, mut inputs)) = rewritten {
                    *revised = invocation;
                    files.append(&mut inputs);
                }
            }
            let mut command = self.link_command_line(&revised, custom);
            let mut implicit = Vec::new();
            let mut scripted = false;
            if self.command_exceeds_budget(&command) {
                if self.commands.windows() {
                    // Keep the existing model-free response path for hand-built graphs.
                    if files.is_empty() && self.command_settings.model.is_none() {
                        continue;
                    }
                    let command_too_long = revised.iter().any(|invocation| {
                        let command = self.command_line(std::slice::from_ref(invocation), custom);
                        String::from_utf8_lossy(&command).encode_utf16().count() >= 8180
                    });
                    if command_too_long {
                        return Err(self.link_command_too_long(raw));
                    }
                    let root = path::from_native(self.build_dir);
                    if let Some(script) =
                        self.commands
                            .custom_script(&revised, &root, !self.prefix.is_empty())
                    {
                        let digest = HashAlgo::Sha256.hex_digest(&script);
                        let name = format!("CMakeFiles/wefti-link-{digest}.cmd");
                        write_if_changed(host, &self.build_dir.join(&name), &script)?;
                        let file = self.node(name.as_bytes());
                        let argument = [b"\"".as_slice(), &file, b"\""].concat();
                        command = self.commands.cmd(&argument);
                        implicit.push(file);
                        scripted = true;
                    } else {
                        return Err(self.link_command_too_long(raw));
                    }
                } else {
                    command = self.posix_link_script(host, raw, &revised, custom, &mut implicit)?;
                    scripted = true;
                }
            }
            let native = if !custom
                && !scripted
                && let [file] = files.as_slice()
            {
                Some((self.node(&file.path), file.contents.clone()))
            } else {
                for file in &files {
                    file.write(host, self.build_dir)?;
                    implicit.push(self.node(&file.path));
                }
                None
            };
            if !files.is_empty() || scripted {
                self.link_commands.insert(
                    output.clone(),
                    LinkCommand {
                        command: command.into(),
                        files: implicit,
                        native_response: native,
                        target_response: None,
                    },
                );
            }
        }
        Ok(())
    }

    /// Move the objects and libraries of a POSIX target link into one response
    /// file, as the CMake link rule does: `@file` replaces `<OBJECTS>`, and
    /// `<LINK_LIBRARIES>` leaves the command line.
    ///
    /// Return `None` if the rule does not have exactly one object list before its
    /// libraries, or if the command stays too long.
    fn target_link_response(
        &self,
        invocations: &[Invocation],
        target: &[u8],
    ) -> Option<LinkCommand> {
        let is_objects = |role| role == ResponseRole::Objects;
        let mut linkers = invocations.iter().enumerate().filter(|(_, invocation)| {
            invocation
                .link_response
                .as_ref()
                .is_some_and(|settings| settings.spans.iter().any(|span| is_objects(span.role)))
        });
        let (index, invocation) = linkers.next()?;
        let settings = invocation.link_response.as_ref()?;
        if linkers.next().is_some()
            || settings.quoting != ResponseQuoting::Gnu
            || invocation.working_dir.is_some()
        {
            return None;
        }
        let mut spans = settings.spans.iter().filter(|span| is_objects(span.role));
        let objects = spans.next()?;
        if spans.next().is_some() {
            return None;
        }
        let all_args = invocation.argv().as_slice();
        let object_args = all_args.get(objects.argv.clone())?;
        let invocation_shell = invocation.shell();
        let object_text = invocation_shell.get(objects.shell.clone())?;
        let move_libraries = settings.libraries != Some(false);
        let library_spans: Vec<_> = settings
            .spans
            .iter()
            .filter(|span| move_libraries && !is_objects(span.role))
            .collect();
        // CMake separates the empty `<LINK_PATH>` from the libraries.
        let mut libraries = if move_libraries {
            b" ".to_vec()
        } else {
            Vec::new()
        };
        if move_libraries && library_spans.is_empty() {
            libraries.push(b' ');
        }
        for span in &library_spans {
            libraries.push(b' ');
            libraries.extend_from_slice(invocation_shell.get(span.shell.clone())?);
        }
        let mut shortened = invocation.clone();
        for span in library_spans.iter().rev() {
            if span.shell.start < objects.shell.end
                || span.argv.start < objects.argv.end
                || span.argv.end > shortened.argv().len()
            {
                return None;
            }
            shortened.argv_mut().drain(span.argv.clone());
            let mut text = shortened.take_shell();
            let start = text.get(..span.shell.start)?.trim_ascii_end().len();
            text.get(start..span.shell.end)?;
            text.drain(start..span.shell.end);
            shortened.set_shell(text);
        }
        let (mut linker, files) = link_response::rewrite_for_target(
            &shortened,
            (target, self.config, 0),
            self.build_dir,
            |role, _, _| is_objects(role),
        )?;
        let [file] = files.as_slice() else {
            return None;
        };
        // Empty placeholders leave no separators at the end of the CMake command.
        if move_libraries {
            let mut text = linker.take_shell();
            while text.ends_with(b" ") && !text.ends_with(b"\\ ") {
                text.pop();
            }
            linker.set_shell(text);
        }
        let mut revised = invocations.to_vec();
        *revised.get_mut(index)? = linker;
        let command = self.link_command_line(&revised, false);
        (!self.command_exceeds_budget(&command)).then(|| LinkCommand {
            command: command.into(),
            files: Vec::new(),
            native_response: None,
            target_response: Some(TargetResponse {
                file: self.node(&file.path),
                objects: object_args.iter().map(|arg| self.node(arg)).collect(),
                object_text: object_text.into(),
                libraries: libraries.into(),
            }),
        })
    }

    fn posix_link_script(
        &self,
        host: &dyn Host,
        output: &BString,
        invocations: &[Invocation],
        custom: bool,
        implicit: &mut Vec<BString>,
    ) -> Result<Vec<u8>, GenError> {
        let mut script = b"set -e\n".to_vec();
        for invocation in invocations {
            let command = self.command_line(std::slice::from_ref(invocation), custom);
            if self.command_exceeds_budget(&command) {
                return Err(self.link_command_too_long(output));
            }
            // Isolate explicit directory changes and shell variables to this command.
            script.extend_from_slice(b"( ");
            script.extend_from_slice(&command);
            script.extend_from_slice(b" )\n");
        }
        let digest = HashAlgo::Sha256.hex_digest(&script);
        let name = format!("CMakeFiles/wefti-link-{digest}.sh");
        let file = self.build_dir.join(&name);
        write_if_changed(host, &file, &script)?;
        implicit.push(self.node(name.as_bytes()));
        let path = quote(&path::from_native(&file));
        Ok([
            b"sh -c 'exec sh \"$1\"' ".as_slice(),
            digest.as_bytes(),
            b" ",
            &path,
        ]
        .concat())
    }

    fn link_command_too_long(&self, output: &BString) -> GenError {
        generation_error(
            self.build_dir,
            format!(
                "The link command for {output} exceeds the shell argument limit. Check CMAKE_<LANG>_RESPONSE_FILE_LINK_FLAG and CMAKE_<LANG>_USE_RESPONSE_FILE_FOR_OBJECTS."
            ),
        )
    }
}

impl Graph<'_> {
    pub(crate) fn prepare_custom_scripts(&mut self, host: &dyn Host) -> Result<(), GenError> {
        self.prepare_link_commands(host)?;
        let build = path::from_native(self.build_dir);
        for (step, nodes) in self.input.steps.iter().zip(&self.steps) {
            let BuildStep::Custom(custom) = step else {
                continue;
            };
            let Some(output) = nodes.outputs.first() else {
                continue;
            };
            if self.link_commands.contains_key(output) {
                continue;
            }
            let Some(script) =
                self.commands
                    .custom_script(&custom.invocations, &build, !self.prefix.is_empty())
            else {
                continue;
            };
            let digest = wefti_base::hash::HashAlgo::Sha256.hex_digest(&script);
            let name = format!("CMakeFiles/wefti-custom-{digest}.cmd");
            crate::write_if_changed(host, &self.build_dir.join(&name), &script)?;
            self.custom_scripts
                .insert(output.clone(), self.node(name.as_bytes()));
        }
        Ok(())
    }
}
