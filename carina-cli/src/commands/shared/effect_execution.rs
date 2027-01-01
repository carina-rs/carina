//! Helpers for reporting state-only effects with user feedback.

use crate::output_style::Colorize;
use carina_core::effect::Effect;

/// Format a single state-only effect line for `apply` output.
///
/// Extracted so the rendering can be asserted without intercepting
/// stdout. carina#3332: the `Remove` arm previously led with a red
/// lowercase `x`, which is visually indistinguishable from the `✗`
/// failure indicator used elsewhere in the apply output. The leading
/// token here is now a neutral `~` and the operation name
/// (`removed-from-state`) carries the meaning, so a state-only
/// success line can never be misread as a failure.
fn format_state_only_effect_line<S>(
    color_mode: crate::output_style::ColorMode,
    effect: &Effect<S>,
) -> Option<String> {
    match effect {
        Effect::Remove { id } => Some(format!(
            "  {} removed-from-state {}",
            "~".yellow(color_mode),
            id
        )),
        Effect::Move(move_edge) => {
            let from = move_edge.from();
            let to = move_edge.to();
            Some(format!(
                "  {} Moving {} -> {}",
                "->".yellow(color_mode),
                from,
                to
            ))
        }
        Effect::ReleaseListKeys {
            id,
            attribute,
            keys,
            ..
        } => Some(format!(
            "  {} Released {} key{} from authored state for {}.{}",
            "!".yellow(color_mode),
            keys.len(),
            if keys.len() == 1 { "" } else { "s" },
            id,
            attribute,
        )),
        Effect::Read { .. }
        | Effect::Create(_)
        | Effect::ResumeCreate { .. }
        | Effect::Update { .. }
        | Effect::Delete { .. }
        | Effect::Import { .. }
        | Effect::Wait { .. }
        | Effect::DeferredCreate(_)
        | Effect::DeferredReplace(_) => None,
    }
}

/// Report state-only effects (remove, move, keyed-list release) and return
/// their success count.
///
/// State writeback applies these effects to every checkpoint and to the final
/// state; this function only emits their user-facing output.
pub(crate) fn execute_state_only_effects<S>(
    color_mode: crate::output_style::ColorMode,
    plan: &carina_core::plan::Plan<S>,
    removals: &super::managed_refresh::ApplyStateRemovals,
) -> Result<usize, crate::error::AppError> {
    let effects = plan.effects();
    removals.validate(effects)?;
    let mut completed = 0;
    for effect in effects {
        if let Effect::Remove { id } = effect {
            match removals.authority(id)? {
                super::managed_refresh::RemovalAuthority::ConfirmedMissing(_) => {
                    completed += 1;
                    continue;
                }
                super::managed_refresh::RemovalAuthority::AlreadyRemoved => {
                    println!("{}: already removed from state", id.human());
                    continue;
                }
                super::managed_refresh::RemovalAuthority::Explicit
                | super::managed_refresh::RemovalAuthority::RecordedInSavedPlan => {}
            }
        }
        if let Some(line) = format_state_only_effect_line(color_mode, effect) {
            println!("{}", line);
            completed += 1;
        }
    }
    for (id, key) in plan.standalone_abandoned_deposed_generations() {
        println!(
            "  {} {} {} {}",
            "~".yellow(color_mode),
            id.display_type().cyan(color_mode).bold(color_mode),
            id.identity_str().yellow(color_mode).bold(color_mode),
            carina_core::plan_tree::abandoned_deposed_note(key).dimmed(color_mode),
        );
        completed += 1;
    }
    Ok(completed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use carina_core::resource::ResourceId;

    /// carina#3332: the state-only `Remove` line must not shape-collide
    /// with the `✗` failure indicator. The previous output led with a
    /// red lowercase `x`, which in monospace terminals reads as
    /// failure. The fix moves the meaning into a word
    /// (`removed-from-state`) and uses a non-cross leading token, so
    /// the rendered line contains no `x` / `✗` glyph at all.
    #[test]
    fn remove_effect_line_has_no_failure_shaped_glyph() {
        let color_mode = crate::output_style::ColorMode::Ansi;

        let id =
            ResourceId::with_identity("aws.route53.RecordSet", "aws_route53_record_set_7059de08");
        let line = format_state_only_effect_line(
            color_mode,
            &Effect::<carina_core::resource::ModuleSource>::Remove {
                id: carina_core::resource::ResolvedResourceId::new(id.clone()),
            },
        )
        .expect("Remove must render a line");

        // No literal `x` or `✗` anywhere — the leading token and the
        // word `removed-from-state` are both x-free.
        assert!(
            !line.contains('x'),
            "rendered Remove line must contain no lowercase `x` glyph \
             (it shape-collides with the failure indicator); got: {line:?}"
        );
        assert!(
            !line.contains('✗'),
            "rendered Remove line must contain no `✗`; got: {line:?}"
        );
        // The operation name and the id are both present in plain form
        // so the user can read what happened to which resource.
        assert!(
            line.contains("removed-from-state"),
            "rendered Remove line must name the operation; got: {line:?}"
        );
        assert!(
            line.contains(&id.to_string()),
            "rendered Remove line must include the resource id; got: {line:?}"
        );
    }

    /// The Move arm is out of scope for #3332 (its leading `->` does
    /// not collide with `✗`), so its rendering must stay byte-identical.
    /// This pins the format so a future sweep of state-only output
    /// does not change it by accident.
    #[test]
    fn move_effect_line_format_is_unchanged() {
        let color_mode = crate::output_style::ColorMode::Plain;

        let from = ResourceId::with_identity("aws.s3.Bucket", "old");
        let to = ResourceId::with_identity("aws.s3.Bucket", "new");
        let line = format_state_only_effect_line(
            color_mode,
            &Effect::<carina_core::resource::ModuleSource>::Move(
                carina_core::effect::MoveEdge::for_test(
                    carina_core::resource::ResolvedResourceId::new(from.clone()),
                    carina_core::resource::ResolvedResourceId::new(to.clone()),
                    None,
                ),
            ),
        )
        .expect("Move must render a line");

        assert_eq!(line, format!("  -> Moving {} -> {}", from, to));
    }
}
