use wefti_base::BString;
use wefti_model::{GeneratorKind, TargetEvent};

use crate::{BuildStep, CustomStep, ResolveError, usage::UsageResolver};

use super::{Commands, GraphSink, TargetPlan, command_path};
use crate::lower::custom::{TraceRoots, command_outputs, remove_own_outputs};

impl TargetPlan<'_> {
    pub(super) fn add_utility_commands(
        &mut self,
        commands: &Commands<'_>,
        usage: &mut UsageResolver<'_>,
        sink: &mut GraphSink<'_>,
    ) -> Result<(), ResolveError> {
        let ninja = self.model.generator.is_some_and(GeneratorKind::is_ninja);
        let multi = self.model.generator == Some(GeneratorKind::NinjaMultiConfig);
        let events @ [pre_build, post_build] =
            [Some(TargetEvent::PreBuild), Some(TargetEvent::PostBuild)];
        let both = [None, pre_build, post_build];
        let mut utility =
            self.utility_recipe(commands, usage, if ninja { &[None] } else { &both })?;
        if ninja {
            let mut after = self.utility_recipe(commands, usage, &events)?;
            if after != CustomStep::default() {
                after.depends.extend(utility.outputs.iter().cloned());
                after.depends.extend(utility.byproducts.iter().cloned());
                let traced = self.traced_output_paths(commands, usage)?;
                let mut depends: indexmap::IndexSet<_> =
                    std::mem::take(&mut after.depends).into_iter().collect();
                depends.extend(traced);
                after.depends = depends.into_iter().collect();
                if after.comment.is_none() {
                    after.comment =
                        Some(format!("Running utility command for {}", self.target.name).into());
                }
                let path: BString = if multi {
                    [
                        b"CMakeFiles/".as_slice(),
                        &self.config.0,
                        b"/",
                        &self.target.name,
                        b".util",
                    ]
                    .concat()
                    .into()
                } else {
                    [b"CMakeFiles/".as_slice(), &self.target.name, b".util"]
                        .concat()
                        .into()
                };
                let dir = &self.model.dir(self.target.dir).binary_dir;
                after
                    .outputs
                    .insert(0, command_path(self.model, dir, &path));
                self.add_utility_recipe(commands, sink, std::mem::take(&mut utility));
                utility = after;
            }
        }
        self.add_utility_recipe(commands, sink, utility);
        Ok(())
    }

    fn traced_output_paths(
        &self,
        commands: &Commands<'_>,
        usage: &mut UsageResolver<'_>,
    ) -> Result<Vec<BString>, ResolveError> {
        let steps = commands.ordered_source_steps(TraceRoots {
            events: self.trace_roots.events.clone(),
            sources: self.trace_roots.sources.clone(),
            utility: self.trace_roots.utility.clone(),
        });
        let mut paths = Vec::new();
        for step in steps {
            let Some(command) = commands
                .owners
                .get(&step)
                .and_then(|owner| self.model.command(owner.command))
            else {
                continue;
            };
            let (outputs, byproducts) = command_outputs(self.model, command, self.config, usage)?;
            paths.extend(
                outputs
                    .into_iter()
                    .chain(byproducts)
                    .map(|path| crate::lower::build_relative(self.model, &path)),
            );
        }
        Ok(paths)
    }

    fn utility_recipe(
        &mut self,
        commands: &Commands<'_>,
        usage: &mut UsageResolver<'_>,
        events: &[Option<TargetEvent>],
    ) -> Result<CustomStep, ResolveError> {
        commands.events(
            self.resolved.id,
            events,
            usage,
            (
                &mut self.steps,
                &mut self.dependencies,
                &mut self.trace_roots,
            ),
            self.ide_steps.as_mut(),
        )
    }

    fn add_utility_recipe(
        &mut self,
        commands: &Commands<'_>,
        sink: &mut GraphSink<'_>,
        mut recipe: CustomStep,
    ) {
        if recipe == CustomStep::default() {
            return;
        }
        remove_own_outputs(&mut recipe);
        recipe
            .depends
            .retain(|dep| dep != &self.target.name || commands.producer(dep).is_some());
        self.dependencies.shift_remove(&self.resolved.id);
        let index = sink.push(BuildStep::Custom(recipe));
        self.steps.insert(index);
        sink.utility_steps.insert(index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_host::PureHost;
    use wefti_model::{
        BT, CustomCommand, CustomCommandKind, DirId, ProjectModel, Target, TargetKind, TargetOrigin,
    };

    #[test]
    fn ninja_utility_events_depend_on_all_traced_outputs_and_byproducts()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        model.generator = Some(GeneratorKind::Ninja);
        model.set_root_dirs("/src".into(), "/out".into());
        let entry = |value: &str| BT::new(BString::from(value), Default::default());
        let mut generated = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::Output,
            Default::default(),
            Default::default(),
        );
        generated
            .outputs
            .extend([entry("/out/main"), entry("/out/other")]);
        generated.byproducts.push(entry("/out/extra"));
        generated
            .command_lines
            .push(vec!["touch".into(), "main".into()]);
        model.add_command(generated)?;
        let id = model.add_target(Target::new(
            "products".into(),
            TargetKind::Utility,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        ))?;
        let mut utility = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::Utility(id),
            Default::default(),
            Default::default(),
        );
        utility.depends.push(entry("main"));
        model.add_command(utility)?;
        let mut post = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::TargetEvent {
                target: id,
                event: TargetEvent::PostBuild,
            },
            Default::default(),
            Default::default(),
        );
        post.byproducts.push(entry("/out/post"));
        post.depends.push(entry("post"));
        post.command_lines.push(vec!["touch".into(), "post".into()]);
        model.add_command(post)?;
        let result = crate::resolve(&model, &PureHost::default(), &[])?;
        let step = result
            .graphs
            .iter()
            .flat_map(|graph| &graph.steps)
            .find_map(|step| match step {
                BuildStep::Custom(step)
                    if step
                        .outputs
                        .iter()
                        .any(|path| path == "CMakeFiles/products.util") =>
                {
                    Some(step)
                }
                _ => None,
            })
            .ok_or("Missing utility event step.")?;
        assert_eq!(
            step.depends,
            ["CMakeFiles/products", "main", "other", "extra"]
        );
        assert_eq!(step.byproducts, ["post"]);
        Ok(())
    }
}
