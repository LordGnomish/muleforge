//! Per-flow documentation pages.

use crate::ast::camel_ir::{CamelProject, Expression, RouteEndpoint, RouteStep};
use crate::report::MigrationReport;
use crate::Result;
use std::path::Path;

pub fn generate(ir: &CamelProject, report: &MigrationReport, docs_dir: &Path) -> Result<()> {
    let flows_dir = docs_dir.join("flows");
    std::fs::create_dir_all(&flows_dir)?;

    for route in &ir.routes {
        let mut md = String::new();
        md.push_str(&format!("# {}\n\n", route.id));

        md.push_str(&describe_source(&route.source));
        md.push_str(&format!("**Steps:** {}\n\n", route.steps.len()));

        if !route.on_exceptions.is_empty() {
            md.push_str(&format!(
                "**Exception handlers:** {}\n\n",
                route.on_exceptions.len()
            ));
        }

        md.push_str("## Processing Steps\n\n");
        for (i, step) in route.steps.iter().enumerate() {
            md.push_str(&format!("{}. {}\n", i + 1, describe_step(step)));
        }

        // Link related migration decisions
        let related: Vec<_> = report
            .decisions
            .iter()
            .filter(|d| d.flow_name.as_deref() == Some(&route.id))
            .collect();
        if !related.is_empty() {
            md.push_str("\n## Migration Decisions\n\n");
            for d in related {
                md.push_str(&format!(
                    "- `{}` — {:?}: {}\n",
                    d.mule_element, d.status, d.rationale
                ));
            }
        }

        let filename = route.id.replace(' ', "-").to_lowercase();
        std::fs::write(flows_dir.join(format!("{}.md", filename)), md)?;
    }

    Ok(())
}

/// The paragraph about the endpoint the route consumes from, for the page
/// of its flow.
///
/// For a source that is not migrated that endpoint is a `direct:` endpoint
/// nothing sends to. The page says so, instead of listing it like the
/// source of a flow that runs. For a source that is converted on an
/// assumption it says that the endpoint is to review.
fn describe_source(source: &RouteEndpoint) -> String {
    let mut md = format!("**Source endpoint:** `{}`\n\n", source.uri());
    if let RouteEndpoint::Unmigrated { element, .. } = source {
        md.push_str(&format!(
            "**Source not migrated:** `{element}` - the route consumes from the `direct:` \
             endpoint above instead, which nothing sends to, so its steps do not run (see the \
             TODO in the route class)\n\n"
        ));
    }
    if let RouteEndpoint::ToReview { element, .. } = source {
        md.push_str(&format!(
            "**Source to review:** `{element}` - the endpoint above is converted on an \
             assumption (see the TODO in the route class)\n\n"
        ));
    }
    md
}

/// One line about a step of the route, for the page of its flow.
///
/// A step whose value is a Mule expression that is not converted is
/// emitted as a step that throws, and a choice condition that is not
/// converted as a predicate that throws. The page says that, instead of
/// describing the step the route does not have.
fn describe_step(step: &RouteStep) -> String {
    if step.is_unconverted() {
        let what = match step {
            RouteStep::SetBody { .. } => "set message body".to_string(),
            RouteStep::SetHeader { name, .. } => format!("set header `{name}`"),
            RouteStep::SetProperty { name, .. } => format!("set property `{name}`"),
            _ => "split".to_string(),
        };
        return format!(
            "**Not migrated:** {what} - its value is a Mule expression that is not converted, \
             the route fails at this step (see the TODO in the route class)"
        );
    }
    match step {
        RouteStep::SetBody { .. } => "Set message body".into(),
        RouteStep::SetHeader { name, .. } => format!("Set header `{}`", name),
        RouteStep::SetProperty { name, .. } => format!("Set property `{}`", name),
        RouteStep::RemoveProperty { name } => format!("Remove property `{}`", name),
        RouteStep::Log { message, .. } => {
            format!("Log: {}", message.chars().take(60).collect::<String>())
        }
        RouteStep::ToUri(uri) => format!("Send to `{}`", uri),
        RouteStep::ProcessBean(b) => format!("Process bean `{}`", b),
        RouteStep::Choice { whens, .. } => {
            let count =
                |wanted: fn(&Expression) -> bool| whens.iter().filter(|(c, _)| wanted(c)).count();
            let unconverted = count(|c| matches!(c, Expression::Unconverted { .. }));
            let to_review = count(
                |c| matches!(c, Expression::PropertyEquals { review, .. } if !review.is_empty()),
            );
            let mut notes = String::new();
            if unconverted > 0 {
                notes.push_str(&format!(
                    "; **not migrated: {unconverted} of {} conditions** - a message that \
                     reaches one of them fails there",
                    whens.len()
                ));
            }
            if to_review > 0 {
                notes.push_str(&format!(
                    "; to review: {to_review} of {} conditions, converted on an assumption",
                    whens.len()
                ));
            }
            if !notes.is_empty() {
                notes.push_str("; see the TODO in the route class");
            }
            format!("Choice router ({} branches{notes})", whens.len())
        }
        RouteStep::Split {
            parallel, source, ..
        } => {
            let kind = if *parallel { "Parallel split" } else { "Split" };
            if source.review.is_empty() {
                kind.into()
            } else {
                format!(
                    "{kind} (to review: converted on an assumption or not the same as the Mule \
                     {}, see the TODO in the route class)",
                    source.element_name()
                )
            }
        }
        RouteStep::Marshal(fmt) => format!("Marshal ({:?})", fmt),
        RouteStep::Unmarshal(fmt) => format!("Unmarshal ({:?})", fmt),
        RouteStep::Transform { bean_ref } => format!("Transform via `{}`", bean_ref),
        RouteStep::ThrowException { class, .. } => format!("Throw `{}`", class),
        // The first line: a comment of several lines (the TODO of a
        // scatter-gather) would break the list of steps.
        RouteStep::RawDsl(dsl) => format!(
            "Custom: {}",
            dsl.lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(60)
                .collect::<String>()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::camel_ir::{ComparedValue, Expression, SplitSource};

    /// A source that is not migrated is a `direct:` endpoint nothing sends
    /// to. The page must not list it like the source of a flow that runs.
    #[test]
    fn source_that_is_not_migrated_is_described_as_not_migrated() {
        assert_eq!(
            describe_source(&RouteEndpoint::Unmigrated {
                element: "sftp:listener".into(),
                placeholder: "sftp-listener-ordersFlow".into(),
                notes: vec!["why".into()],
            }),
            "**Source endpoint:** `direct:sftp-listener-ordersFlow`\n\n\
             **Source not migrated:** `sftp:listener` - the route consumes from the `direct:` \
             endpoint above instead, which nothing sends to, so its steps do not run (see the \
             TODO in the route class)\n\n"
        );
    }

    /// A source that is converted on an assumption runs: the page shows
    /// its endpoint, and says that it is to review.
    #[test]
    fn source_that_is_converted_on_an_assumption_is_described_as_to_review() {
        assert_eq!(
            describe_source(&RouteEndpoint::ToReview {
                uri: "timer:nightlyFlow?period=5000&delay=0".into(),
                element: "scheduler".into(),
                review: vec!["why".into()],
            }),
            "**Source endpoint:** `timer:nightlyFlow?period=5000&delay=0`\n\n\
             **Source to review:** `scheduler` - the endpoint above is converted on an \
             assumption (see the TODO in the route class)\n\n"
        );
    }

    #[test]
    fn source_that_is_migrated_is_described_as_before() {
        assert_eq!(
            describe_source(&RouteEndpoint::Uri(
                "platform-http:/orders?httpMethodRestrict=GET".into()
            )),
            "**Source endpoint:** `platform-http:/orders?httpMethodRestrict=GET`\n\n"
        );
        assert_eq!(
            describe_source(&RouteEndpoint::Direct("shared".into())),
            "**Source endpoint:** `direct:shared`\n\n"
        );
    }

    fn unconverted() -> Expression {
        Expression::Unconverted {
            original: "#[now()]".into(),
            reason: "why".into(),
        }
    }

    fn constant() -> Expression {
        Expression::Constant("text".into())
    }

    /// A step whose value is not converted is emitted as a step that
    /// throws. The page must not say that it sets something.
    #[test]
    fn step_with_an_unconverted_value_is_described_as_not_migrated() {
        let fails = "its value is a Mule expression that is not converted, the route fails at \
                     this step (see the TODO in the route class)";
        for (step, what) in [
            (
                RouteStep::SetBody {
                    expression: unconverted(),
                },
                "set message body".to_string(),
            ),
            (
                RouteStep::SetHeader {
                    name: "x-id".into(),
                    expression: unconverted(),
                },
                "set header `x-id`".to_string(),
            ),
            (
                RouteStep::SetProperty {
                    name: "id".into(),
                    expression: unconverted(),
                },
                "set property `id`".to_string(),
            ),
            (
                RouteStep::Split {
                    expression: unconverted(),
                    parallel: false,
                    stop_on_exception: false,
                    aggregation_strategy: None,
                    source: SplitSource::default(),
                    steps: vec![],
                },
                "split".to_string(),
            ),
        ] {
            assert_eq!(
                describe_step(&step),
                format!("**Not migrated:** {what} - {fails}")
            );
        }
    }

    #[test]
    fn step_with_a_converted_value_is_described_as_before() {
        assert_eq!(
            describe_step(&RouteStep::SetBody {
                expression: constant()
            }),
            "Set message body"
        );
        assert_eq!(
            describe_step(&RouteStep::SetProperty {
                name: "id".into(),
                expression: constant()
            }),
            "Set property `id`"
        );
        assert_eq!(
            describe_step(&RouteStep::SetHeader {
                name: "x-id".into(),
                expression: constant()
            }),
            "Set header `x-id`"
        );
    }

    /// A choice says how many of its conditions fail instead of deciding,
    /// and how many are converted on an assumption.
    #[test]
    fn choice_says_which_of_its_conditions_are_not_migrated_or_to_review() {
        let compared = |review: Vec<String>| Expression::PropertyEquals {
            original: "#[vars.a == 'x']".into(),
            name: "a".into(),
            value: ComparedValue::Text("x".into()),
            negated: false,
            review,
        };
        let choice = |conditions: Vec<Expression>| RouteStep::Choice {
            whens: conditions.into_iter().map(|c| (c, vec![])).collect(),
            otherwise: None,
        };

        assert_eq!(
            describe_step(&choice(vec![compared(vec![]), compared(vec![])])),
            "Choice router (2 branches)"
        );
        assert_eq!(
            describe_step(&choice(vec![
                compared(vec![]),
                unconverted(),
                unconverted()
            ])),
            "Choice router (3 branches; **not migrated: 2 of 3 conditions** - a message that \
             reaches one of them fails there; see the TODO in the route class)"
        );
        assert_eq!(
            describe_step(&choice(vec![compared(vec!["check".into()])])),
            "Choice router (1 branches; to review: 1 of 1 conditions, converted on an \
             assumption; see the TODO in the route class)"
        );
        assert_eq!(
            describe_step(&choice(vec![compared(vec!["check".into()]), unconverted()])),
            "Choice router (2 branches; **not migrated: 1 of 2 conditions** - a message that \
             reaches one of them fails there; to review: 1 of 2 conditions, converted on an \
             assumption; see the TODO in the route class)"
        );
    }

    /// A split that is converted on an assumption is in the route, with a
    /// TODO: the page says that it is to review.
    #[test]
    fn split_to_review_says_so() {
        let split = |parallel: bool, review: &[&str]| RouteStep::Split {
            expression: Expression::Simple("${body}".into()),
            parallel,
            stop_on_exception: true,
            aggregation_strategy: None,
            steps: vec![],
            source: SplitSource {
                element: "foreach".into(),
                attribute: "collection".into(),
                original: None,
                review: review.iter().map(|note| note.to_string()).collect(),
            },
        };
        assert_eq!(
            describe_step(&split(false, &["assumed"])),
            "Split (to review: converted on an assumption or not the same as the Mule foreach, \
             see the TODO in the route class)"
        );
        assert_eq!(describe_step(&split(false, &[])), "Split");
        assert_eq!(describe_step(&split(true, &[])), "Parallel split");
    }

    /// A comment step of several lines is named by its first line: the
    /// rest would start new lines in the numbered list of steps.
    #[test]
    fn comment_step_is_described_by_its_first_line() {
        assert_eq!(
            describe_step(&RouteStep::RawDsl(
                "TODO: review this scatter-gather, it is not migrated\n- why".into()
            )),
            "Custom: TODO: review this scatter-gather, it is not migrated"
        );
        assert_eq!(
            describe_step(&RouteStep::RawDsl("// DataWeave: %dw 2.0".into())),
            "Custom: // DataWeave: %dw 2.0"
        );
    }
}
