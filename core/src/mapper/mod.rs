//! Mapper: transforms Mule AST -> Camel IR using YAML-defined rules and
//! optionally an LLM fallback for semantics rules cannot express.

use std::path::Path;

use crate::ast::camel_ir::*;
use crate::ast::mule_ast::{MuleElement, MuleProject};
use crate::llm::LlmProvider;
use crate::report::{DecisionStatus, MappingDecision};
use crate::Result;

mod variables;

/// What the mapping of a processor can look at beyond the processor: the
/// rest of the application.
#[derive(Clone, Copy, Default)]
struct App<'a> {
    /// The flows and sub-flows of the project, as they are mapped to
    /// routes: what a `flow-ref` can point at.
    flows: &'a [crate::ast::mule_ast::MuleFlow],
    /// The other top-level elements (a global error handler, ...), which
    /// are not migrated.
    globals: &'a [MuleElement],
}

pub struct Rule {
    pub id: String,
    pub mule_ns: String,
    pub mule_name: String,
    /// The endpoint URI, with `{attr}` for the value of an attribute of the
    /// Mule element and `{config.attr}` for one of the element its
    /// `config-ref` names. `{{key}}` and `${...}` are left to Camel. Every
    /// placeholder in it is needed: an element that has no value for one of
    /// them is not migrated.
    pub camel_uri_template: Option<String>,
    /// Camel endpoint options appended to the URI as a query string, in
    /// declaration order: `(option name, value template)`, with the same
    /// placeholders as the URI template. These are the options the endpoint
    /// works without: an option whose template names a value the element
    /// does not have is left out.
    pub camel_params: Vec<(String, String)>,
    pub camel_component: Option<String>,
    pub maven_deps: Vec<MavenDependency>,
    pub notes: String,
}

/// Endpoint options of the built-in Kafka mappings (same as the
/// `camel_params` of the rules in `mappings/kafka.yaml`): brokers from the
/// `config-ref` target, consumer group from the listener itself.
const KAFKA_CONSUMER_PARAMS: &[(&str, &str)] = &[
    ("brokers", "{config.bootstrapServers}"),
    ("groupId", "{groupId}"),
];
const KAFKA_PRODUCER_PARAMS: &[(&str, &str)] = &[("brokers", "{config.bootstrapServers}")];

pub fn load_rules(mappings_dir: &Path) -> Result<Vec<Rule>> {
    let mut rules = Vec::new();
    if !mappings_dir.is_dir() {
        return Ok(rules);
    }
    for entry in std::fs::read_dir(mappings_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("yaml")
            || path.extension().and_then(|e| e.to_str()) == Some("yml")
        {
            let content = std::fs::read_to_string(&path)?;
            if let Ok(yaml) = serde_yaml::from_str::<serde_yaml::Value>(&content) {
                if let Some(mappings) = yaml.get("mappings").and_then(|m| m.as_sequence()) {
                    for m in mappings {
                        let rule = Rule {
                            id: m
                                .get("id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            mule_ns: m
                                .get("mule_ns")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            mule_name: m
                                .get("mule_name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            camel_uri_template: m
                                .get("camel_uri")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            camel_params: parse_camel_params(m.get("camel_params")),
                            camel_component: m
                                .get("camel_component")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            maven_deps: parse_maven_deps(m.get("maven_deps")),
                            notes: m
                                .get("notes")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                        };
                        rules.push(rule);
                    }
                }
            }
        }
    }
    Ok(rules)
}

fn parse_camel_params(val: Option<&serde_yaml::Value>) -> Vec<(String, String)> {
    let Some(map) = val.and_then(|v| v.as_mapping()) else {
        return Vec::new();
    };
    map.iter()
        .filter_map(|(k, v)| Some((k.as_str()?.to_string(), v.as_str()?.to_string())))
        .collect()
}

fn parse_maven_deps(val: Option<&serde_yaml::Value>) -> Vec<MavenDependency> {
    let mut deps = Vec::new();
    if let Some(seq) = val.and_then(|v| v.as_sequence()) {
        for d in seq {
            deps.push(MavenDependency {
                group_id: d
                    .get("group_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                artifact_id: d
                    .get("artifact_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                version: d
                    .get("version")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
            });
        }
    }
    deps
}

pub async fn map_project(
    project: &MuleProject,
    rules: &[Rule],
    _llm: Option<&dyn LlmProvider>,
) -> Result<(CamelProject, Vec<MappingDecision>)> {
    let mut camel = CamelProject {
        name: project.name.clone(),
        ..Default::default()
    };
    let mut decisions = Vec::new();
    let mut all_deps: Vec<MavenDependency> = Vec::new();

    // Always add Quarkus + Camel BOM
    all_deps.push(MavenDependency {
        group_id: "org.apache.camel.quarkus".into(),
        artifact_id: "camel-quarkus-core".into(),
        version: None,
    });
    all_deps.push(MavenDependency {
        group_id: "org.apache.camel.quarkus".into(),
        artifact_id: "camel-quarkus-platform-http".into(),
        version: None,
    });

    let app = App {
        flows: &project.flows,
        globals: &project.globals,
    };
    let source_names = source_names(&project.flows);
    for (flow, source_name) in project.flows.iter().zip(&source_names) {
        if flow.is_sub_flow {
            // Sub-flows map to direct: endpoints
            let route = map_sub_flow(flow, app, rules, &mut decisions, &mut all_deps);
            camel.routes.push(route);
        } else {
            let route = map_flow(flow, source_name, app, rules, &mut decisions, &mut all_deps);
            camel.routes.push(route);
        }
    }

    name_unmigrated_sources(&mut camel.routes);

    // Sub-flows are `from("direct:...")` routes and flow-refs call them with
    // `.to("direct:...")`. Without the direct component the application does
    // not start ("No endpoint could be found for: direct://...").
    if camel.routes.iter().any(route_uses_direct) {
        all_deps.push(MavenDependency {
            group_id: "org.apache.camel.quarkus".into(),
            artifact_id: "camel-quarkus-direct".into(),
            version: None,
        });
    }

    // Deduplicate deps
    let mut seen = std::collections::HashSet::new();
    all_deps.retain(|d| seen.insert(format!("{}:{}", d.group_id, d.artifact_id)));
    camel.maven_dependencies = all_deps;

    // Convert Mule properties to Quarkus properties
    for (k, v) in &project.properties {
        camel.quarkus_properties.insert(k.clone(), v.clone());
    }

    Ok((camel, decisions))
}

/// Whether the route consumes from or sends to a `direct:` endpoint.
fn route_uses_direct(route: &CamelRoute) -> bool {
    let from_direct = match &route.source {
        RouteEndpoint::Direct(_) | RouteEndpoint::Unmigrated { .. } => true,
        RouteEndpoint::Uri(uri) | RouteEndpoint::ToReview { uri, .. } => uri.starts_with("direct:"),
    };
    from_direct
        || steps_use_direct(&route.steps)
        || route
            .on_exceptions
            .iter()
            .any(|handler| steps_use_direct(&handler.steps))
}

fn steps_use_direct(steps: &[RouteStep]) -> bool {
    steps.iter().any(|step| match step {
        RouteStep::ToUri(uri) => uri.starts_with("direct:"),
        RouteStep::Choice { whens, otherwise } => {
            whens.iter().any(|(_, steps)| steps_use_direct(steps))
                || otherwise.as_deref().is_some_and(steps_use_direct)
        }
        RouteStep::Split { steps, .. } => steps_use_direct(steps),
        _ => false,
    })
}

/// `source_name` is the name of the flow as the name of an endpoint (see
/// [`source_names`]), for a source whose endpoint needs a name of its own.
fn map_flow(
    flow: &crate::ast::mule_ast::MuleFlow,
    source_name: &str,
    app: App<'_>,
    rules: &[Rule],
    decisions: &mut Vec<MappingDecision>,
    deps: &mut Vec<MavenDependency>,
) -> CamelRoute {
    let mut steps = Vec::new();
    let mut source = RouteEndpoint::Uri("direct:unknown".into());

    for (i, proc) in flow.processors.iter().enumerate() {
        if i == 0 {
            // First processor is typically the source (listener, scheduler, etc.)
            source = map_source(proc, source_name, rules, decisions, deps);
            continue;
        }
        let step = map_processor(proc, app, rules, decisions, deps);
        steps.extend(step);
    }

    let on_exceptions = flow
        .error_handlers
        .iter()
        .flat_map(|eh| map_error_handler(eh, app, rules, decisions, deps))
        .collect();

    CamelRoute {
        id: flow.name.clone(),
        source,
        steps,
        on_exceptions,
    }
}

/// The route of a `<sub-flow>`: `from("direct:<name>")`, called by the
/// flow-refs that name it.
///
/// A Mule sub-flow has no error handling of its own. It runs as part of the
/// flow that references it, and what fails in it is handled by that flow's
/// error handler. A Camel route always has an error handler (the default
/// one, unless told otherwise), and once that has dealt with a failure the
/// `onException` clauses of the calling route do not run for it. So this
/// route, `RouteEndpoint::Direct` without exception handlers, is the one the
/// emitter writes with `.errorHandler(noErrorHandler())`: its failures go
/// back to the calling route and to that route's clauses.
fn map_sub_flow(
    flow: &crate::ast::mule_ast::MuleFlow,
    app: App<'_>,
    rules: &[Rule],
    decisions: &mut Vec<MappingDecision>,
    deps: &mut Vec<MavenDependency>,
) -> CamelRoute {
    let steps: Vec<RouteStep> = flow
        .processors
        .iter()
        .flat_map(|p| map_processor(p, app, rules, decisions, deps))
        .collect();

    CamelRoute {
        id: flow.name.clone(),
        source: RouteEndpoint::Direct(flow.name.clone()),
        steps,
        on_exceptions: vec![],
    }
}

/// Map the source of a flow. `source_name` is the name of the flow as the
/// name of an endpoint, unique in the application (see [`source_names`]).
fn map_source(
    elem: &MuleElement,
    source_name: &str,
    rules: &[Rule],
    decisions: &mut Vec<MappingDecision>,
    deps: &mut Vec<MavenDependency>,
) -> RouteEndpoint {
    let qname = elem.qualified_name();

    // Try rule match first. A rule with a URI template is the whole
    // mapping, if the element has a value for every placeholder of the
    // template. If it does not, the source is not migrated: an endpoint
    // with a placeholder left in it is not the source of the Mule flow, and
    // the built-in mappings below would make a value up.
    if let Some(rule) = find_rule(rules, &elem.namespace, &elem.name) {
        deps.extend(rule.maven_deps.iter().cloned());
        let endpoint = rule
            .camel_uri_template
            .as_deref()
            .map(|template| (template, rule_endpoint_uri(rule, template, elem)));
        if let Some((template, Err(unfilled))) = &endpoint {
            record_decision(
                decisions,
                elem,
                DecisionStatus::ManualReview,
                Some(&rule.id),
                &format!(
                    "{}. The route consumes from a direct: endpoint that nothing sends to, so \
                     the steps of the flow do not run until from(...) is replaced",
                    unfilled.rationale(elem, rule, template)
                ),
            );
            return RouteEndpoint::Unmigrated {
                element: qname,
                // `name_unmigrated_sources` makes a name of its own of it
                // for every flow.
                placeholder: elem.qualified_name().replace(':', "-"),
                notes: vec![unfilled.note(rule)],
            };
        }
        record_decision(
            decisions,
            elem,
            DecisionStatus::Done,
            Some(&rule.id),
            &rule.notes,
        );
        if let Some((_, Ok(uri))) = endpoint {
            return RouteEndpoint::Uri(uri);
        }
    }

    // Built-in mappings for common sources
    match (elem.namespace.as_str(), elem.name.as_str()) {
        ("http", "listener") => {
            let path = elem.attr("path").unwrap_or("/");
            let method = elem.attr("allowedMethods").unwrap_or("GET");
            record_decision(
                decisions,
                elem,
                DecisionStatus::Done,
                None,
                "HTTP listener -> platform-http endpoint",
            );
            RouteEndpoint::Uri(format!(
                "platform-http:{}?httpMethodRestrict={}",
                path, method
            ))
        }
        ("", "scheduler") | ("scheduler", "scheduler") => {
            map_scheduler(elem, source_name, rules, decisions, deps)
        }
        // Kafka connector 4.x has no topic on <kafka:message-listener>: the
        // subscription (topic patterns, group ID, bootstrap servers) sits on
        // the connection inside its consumer-config, which is not read here.
        // Without a topic there is no endpoint to emit, so flag the listener
        // instead of inventing a topic.
        ("kafka", "message-listener") if !has_attr_value(elem, "topic") => {
            record_decision(
                decisions,
                elem,
                DecisionStatus::ManualReview,
                None,
                "kafka:message-listener has no topic attribute - take the topic, group ID \
                 and brokers from the connection of its consumer-config and set the kafka: \
                 source manually",
            );
            RouteEndpoint::Uri(format!("direct:{}", qname.replace(':', "-")))
        }
        ("kafka", "consumer") | ("kafka", "listener") | ("kafka", "message-listener") => {
            let topic = elem.attr("topic").unwrap_or("default-topic");
            record_decision(
                decisions,
                elem,
                DecisionStatus::Done,
                None,
                "Kafka consumer -> kafka endpoint",
            );
            deps.push(MavenDependency {
                group_id: "org.apache.camel.quarkus".into(),
                artifact_id: "camel-quarkus-kafka".into(),
                version: None,
            });
            RouteEndpoint::Uri(append_uri_params(
                format!("kafka:{}", topic),
                KAFKA_CONSUMER_PARAMS.iter().copied(),
                elem,
            ))
        }
        ("jms", "listener") => {
            let dest = elem.attr("destination").unwrap_or("default-queue");
            record_decision(
                decisions,
                elem,
                DecisionStatus::Done,
                None,
                "JMS listener -> jms endpoint",
            );
            deps.push(MavenDependency {
                group_id: "org.apache.camel.quarkus".into(),
                artifact_id: "camel-quarkus-jms".into(),
                version: None,
            });
            RouteEndpoint::Uri(format!("jms:queue:{}", dest))
        }
        ("file", "listener") | ("file", "read") => {
            let dir = elem.attr("directory").unwrap_or("/tmp/input");
            record_decision(
                decisions,
                elem,
                DecisionStatus::Done,
                None,
                "File listener -> file endpoint",
            );
            deps.push(MavenDependency {
                group_id: "org.apache.camel.quarkus".into(),
                artifact_id: "camel-quarkus-file".into(),
                version: None,
            });
            RouteEndpoint::Uri(format!("file:{}", dir))
        }
        _ => {
            record_decision(
                decisions,
                elem,
                DecisionStatus::ManualReview,
                None,
                &format!("Unknown source: {} - needs manual mapping", qname),
            );
            RouteEndpoint::Uri(format!("direct:{}", qname.replace(':', "-")))
        }
    }
}

/// The source of a flow that starts with a `<scheduler>`.
///
/// A Mule 4 scheduler does not have its schedule in attributes of its own
/// but in the one element of its `<scheduling-strategy>`: a
/// `<fixed-frequency>` or a `<cron>`. The endpoint is the one the rule of
/// that element names (`mappings/scheduler.yaml`: a timer, a quartz
/// endpoint), filled from the schedule as [`read_schedule`] hands it over.
///
/// A scheduler is never reported as done. The endpoint fires when the Mule
/// scheduler does, but two things are not known to be the same and are
/// named in the `TODO` and in the report: what happens when a run of the
/// flow is still in progress at the next tick, and how many instances run
/// the schedule. A scheduler whose schedule cannot be read is not
/// migrated; no schedule is made up for it.
fn map_scheduler(
    elem: &MuleElement,
    source_name: &str,
    rules: &[Rule],
    decisions: &mut Vec<MappingDecision>,
    deps: &mut Vec<MavenDependency>,
) -> RouteEndpoint {
    let not_migrated = |decisions: &mut Vec<MappingDecision>, rule: Option<&Rule>, why: String| {
        record_decision(
            decisions,
            elem,
            DecisionStatus::ManualReview,
            rule.map(|rule| rule.id.as_str()),
            &format!(
                "{} is not migrated: {why}. The route consumes from a direct: endpoint that \
                 nothing sends to, so the steps of the flow do not run until from(...) is replaced",
                elem.qualified_name()
            ),
        );
        RouteEndpoint::Unmigrated {
            element: elem.qualified_name(),
            // `name_unmigrated_sources` makes a name of its own of it for
            // every flow.
            placeholder: elem.qualified_name().replace(':', "-"),
            notes: vec![why],
        }
    };

    let schedule = match read_schedule(elem, source_name) {
        Ok(schedule) => schedule,
        Err(why) => return not_migrated(decisions, None, why),
    };
    let strategy = &schedule.strategy;
    let rule = find_rule(rules, &strategy.namespace, &strategy.name);
    let Some((rule, template)) =
        rule.and_then(|rule| Some((rule, rule.camel_uri_template.as_deref()?)))
    else {
        let why = format!(
            "no mapping rule with a camel_uri is loaded for {}, the element in its \
             scheduling-strategy",
            strategy.qualified_name()
        );
        return not_migrated(decisions, rule, why);
    };
    let uri = match rule_endpoint_uri(rule, template, strategy) {
        Ok(uri) => uri,
        Err(unfilled) => return not_migrated(decisions, Some(rule), unfilled.note(rule)),
    };
    deps.extend(rule.maven_deps.iter().cloned());

    let concurrency = match elem.attr("disallowConcurrentExecution") {
        Some(value) => format!("\"{value}\""),
        None => "not set".to_string(),
    };
    let mut review = vec![
        format!(
            "converted assuming a run of the flow has ended when the next one is due. If it has \
             not, Mule starts the next run all the same, or skips it if \
             disallowConcurrentExecution is true (here: {concurrency}) or under back-pressure; \
             that the Camel {} endpoint does the same is not established, and \
             disallowConcurrentExecution is not carried over",
            uri.split(':').next().unwrap_or_default()
        ),
        "every instance of this application runs the schedule; in a Mule cluster or a \
         multi-worker CloudHub deployment a scheduler runs on the primary node only"
            .to_string(),
    ];
    review.extend(schedule.review);
    record_decision(
        decisions,
        elem,
        DecisionStatus::ManualReview,
        Some(&rule.id),
        &format!("{}; review: {}", rule.notes, review.join(". ")),
    );
    RouteEndpoint::ToReview {
        uri,
        element: elem.qualified_name(),
        review,
    }
}

/// The schedule of a `<scheduler>`, read from its `<scheduling-strategy>`.
struct Schedule {
    /// The element in the `<scheduling-strategy>` (`fixed-frequency` or
    /// `cron`), for its rule. Its attributes are not the ones it is
    /// written with but the schedule in the form a Camel endpoint takes:
    ///
    /// * `flow`: a name for the timer or trigger, see [`source_names`];
    /// * `periodMillis`, `delayMillis`: `frequency` and `startDelay` of a
    ///   `fixed-frequency` in milliseconds, whatever its `timeUnit` is,
    ///   and Mule's defaults (1000 and 0) for the one that is not set;
    /// * `cron`: the `expression` of a `cron` with `+` for the spaces
    ///   between its fields, and `timeZone` as it is written, if it has one.
    strategy: MuleElement,
    /// What has to be reviewed about this schedule in particular.
    review: Vec<String>,
}

/// Read the schedule of `scheduler`. `Err` says why there is none that can
/// be emitted: the scheduler does not have exactly one
/// `<scheduling-strategy>` with exactly one `<fixed-frequency>` or `<cron>`
/// in it, or a value of that element is not one a Camel endpoint can be
/// written from (see [`fixed_frequency_schedule`] and [`cron_schedule`]).
/// Nothing is put in the place of what cannot be read.
fn read_schedule(
    scheduler: &MuleElement,
    source_name: &str,
) -> std::result::Result<Schedule, String> {
    const NOT_MADE_UP: &str = "no schedule is made up for it";
    let names = |elements: &[MuleElement]| {
        let names: Vec<String> = elements.iter().map(MuleElement::qualified_name).collect();
        names.join(", ")
    };
    let scope = match &scheduler.children[..] {
        [only] if only.name == "scheduling-strategy" => only,
        children if !children.iter().any(|c| c.name == "scheduling-strategy") => {
            return Err(format!(
                "the element has no scheduling-strategy: {NOT_MADE_UP}"
            ));
        }
        children => {
            return Err(format!(
                "the element has more in it than one scheduling-strategy ({}): {NOT_MADE_UP}",
                names(children)
            ));
        }
    };
    let strategy = match &scope.children[..] {
        [only] => only,
        [] => return Err(format!("its scheduling-strategy is empty: {NOT_MADE_UP}")),
        several => {
            return Err(format!(
                "its scheduling-strategy has more than one element in it ({}): {NOT_MADE_UP}",
                names(several)
            ));
        }
    };

    let mut review = Vec::new();
    // (the attributes of the schedule, the attributes they are read from)
    let (mut attributes, read): (Vec<(&str, String)>, &[&str]) =
        match (strategy.namespace.as_str(), strategy.name.as_str()) {
            ("", "fixed-frequency") => (
                fixed_frequency_schedule(strategy)?,
                &["frequency", "startDelay", "timeUnit"],
            ),
            ("", "cron") => (
                cron_schedule(strategy, &mut review)?,
                &["expression", "timeZone"],
            ),
            _ => {
                return Err(format!(
                    "its scheduling-strategy is a {}, and only a fixed-frequency or a cron is \
                     read: {NOT_MADE_UP}",
                    strategy.qualified_name()
                ));
            }
        };
    attributes.push(("flow", source_name.to_string()));

    // An attribute that is not read is not carried over, and is named.
    // What Anypoint Studio adds (doc:name, doc:id) is not one.
    let not_carried: Vec<String> = [
        (scheduler, &["disallowConcurrentExecution"][..]),
        (scope, &[]),
        (strategy, read),
    ]
    .iter()
    .flat_map(|(element, read)| {
        let mut names: Vec<&str> = element
            .attributes
            .keys()
            .map(String::as_str)
            .filter(|name| !name.contains(':') && *name != "xmlns" && !read.contains(name))
            .collect();
        names.sort_unstable();
        names
            .into_iter()
            .map(|name| format!("{name} of {}", element.qualified_name()))
    })
    .collect();
    if !not_carried.is_empty() {
        review.push(format!("not carried over: {}", not_carried.join(", ")));
    }

    Ok(Schedule {
        strategy: MuleElement {
            attributes: attributes
                .into_iter()
                .map(|(name, value)| (name.to_string(), value))
                .collect(),
            children: Vec::new(),
            ..strategy.clone()
        },
        review,
    })
}

/// Attribute `name` of the scheduling strategy `strategy`, if it has it.
/// `Err` for a value that is not known when the application is migrated:
/// a `#[...]` expression, or a `${...}` property placeholder the
/// normalizer found no value for in the properties files of the project.
fn schedule_value<'a>(
    strategy: &'a MuleElement,
    name: &str,
) -> std::result::Result<Option<&'a str>, String> {
    match strategy.attr(name) {
        Some(value) if value.contains("#[") || value.contains("${") => Err(format!(
            "{name}=\"{value}\" of its {} is an expression or has a property placeholder that \
             is not resolved: the schedule is not known when the application is migrated",
            strategy.name
        )),
        value => Ok(value),
    }
}

/// `periodMillis` and `delayMillis` of a `<fixed-frequency>`: its
/// `frequency` and `startDelay` in milliseconds.
///
/// Both are in the `timeUnit` of the element. What is not set has the
/// default Mule's documentation gives: `frequency` 1000, `startDelay` 0,
/// `timeUnit` MILLISECONDS. A frequency has to be a whole number greater
/// than 0 and a start delay one of 0 or more, written in digits: what Mule
/// does with anything else is not documented.
fn fixed_frequency_schedule(
    strategy: &MuleElement,
) -> std::result::Result<Vec<(&'static str, String)>, String> {
    const NOT_MADE_UP: &str = "no schedule is made up from it";
    const UNITS: [(&str, u64); 5] = [
        ("MILLISECONDS", 1),
        ("SECONDS", 1_000),
        ("MINUTES", 60_000),
        ("HOURS", 3_600_000),
        ("DAYS", 86_400_000),
    ];
    let unit = schedule_value(strategy, "timeUnit")?.unwrap_or("MILLISECONDS");
    let Some((_, unit_millis)) = UNITS.iter().find(|(name, _)| *name == unit) else {
        return Err(format!(
            "timeUnit=\"{unit}\" of its fixed-frequency is not MILLISECONDS, SECONDS, MINUTES, \
             HOURS or DAYS: {NOT_MADE_UP}"
        ));
    };
    let millis = |name: &str, default: &str, least: u64, range: &str| {
        let value = schedule_value(strategy, name)?.unwrap_or(default);
        let digits = !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
        // `None` for a number that is not a u64: it is too large as well.
        let number = value.parse::<u64>().ok();
        if !digits || number.is_some_and(|number| number < least) {
            return Err(format!(
                "{name}=\"{value}\" of its fixed-frequency is not a whole number {range}: \
                 {NOT_MADE_UP}"
            ));
        }
        // The option of the endpoint is a Java long.
        number
            .and_then(|number| number.checked_mul(*unit_millis))
            .filter(|millis| i64::try_from(*millis).is_ok())
            .map(|millis| millis.to_string())
            .ok_or_else(|| {
                format!(
                    "{name}=\"{value}\" of its fixed-frequency is too large in milliseconds for \
                     the option of an endpoint: {NOT_MADE_UP}"
                )
            })
    };
    Ok(vec![
        (
            "periodMillis",
            millis("frequency", "1000", 1, "greater than 0")?,
        ),
        ("delayMillis", millis("startDelay", "0", 0, "of 0 or more")?),
    ])
}

/// `cron` and, if it has one, `timeZone` of a `<cron>`.
///
/// Mule's scheduler takes Quartz cron expressions, and so does the quartz
/// endpoint of Camel, where a `+` stands for each space of the expression.
/// An expression is only written if it has no other characters than
/// letters, digits and `* ? , / -`, which are written as they are. `#`
/// (the nth weekday of a month) is not one of them: how it has to be
/// written in a URI was not established. The same holds for a time zone:
/// `Europe/Istanbul`, `Etc/GMT-3` and `UTC` are written, `GMT+3` is not
/// (in the `cron` option of the same URI a `+` is a space).
///
/// Without a `timeZone` Mule reads the expression in the time zone of its
/// machine. The endpoint then names none either, and a note for the
/// review says so.
fn cron_schedule(
    strategy: &MuleElement,
    review: &mut Vec<String>,
) -> std::result::Result<Vec<(&'static str, String)>, String> {
    const NOT_WRITTEN: &str = "how to write it in an endpoint URI is not established";
    let is_space = |c: char| c == ' ' || c == '\t';
    let expression = schedule_value(strategy, "expression")?.unwrap_or_default();
    let fields: Vec<&str> = expression
        .split(is_space)
        .filter(|f| !f.is_empty())
        .collect();
    if fields.is_empty() {
        return Err("its cron has no expression: there is no default cron expression".into());
    }
    if let Some(other) = expression
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || is_space(*c) || "*?,/-".contains(*c)))
    {
        return Err(format!(
            "expression=\"{expression}\" of its cron has a character ({other}) other than \
             letters, digits, spaces and * ? , / -: {NOT_WRITTEN}"
        ));
    }
    let mut attributes = vec![("cron", fields.join("+"))];
    match schedule_value(strategy, "timeZone")? {
        Some(zone)
            if !zone.is_empty()
                && zone
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "/_-".contains(c)) =>
        {
            attributes.push(("timeZone", zone.to_string()));
        }
        Some(zone) => {
            return Err(format!(
                "timeZone=\"{zone}\" of its cron is empty or has a character other than \
                 letters, digits and / _ -: {NOT_WRITTEN}"
            ));
        }
        None => review.push(
            "the cron has no timeZone: Mule reads the expression in the time zone of its \
             machine (UTC on CloudHub), and the endpoint names none either. Check that this \
             application runs in the same time zone, or name one on the endpoint"
                .to_string(),
        ),
    }
    Ok(attributes)
}

/// Map one message processor to route steps.
///
/// `app` is the application the processor is part of: what a `flow-ref`
/// can point at, and what sets the variables a condition compares.
fn map_processor(
    elem: &MuleElement,
    app: App<'_>,
    rules: &[Rule],
    decisions: &mut Vec<MappingDecision>,
    deps: &mut Vec<MavenDependency>,
) -> Vec<RouteStep> {
    let qname = elem.qualified_name();

    // Try rule match first. A rule with a URI template is the whole
    // mapping, if the element has a value for every placeholder of the
    // template; if it does not, the element is not migrated and the route
    // fails at this step (see `unfilled_step`). A rule without a template
    // (`set-payload`, `choice-router`, ...) only names the Camel construct:
    // the built-in mapping below does the work and records the element's
    // one decision, under the rule's id. The rule must not report the
    // element as done on its own, the built-in mapping may find that it is
    // not.
    let mut rule_id = None;
    if let Some(rule) = find_rule(rules, &elem.namespace, &elem.name) {
        deps.extend(rule.maven_deps.iter().cloned());
        if let Some(ref template) = rule.camel_uri_template {
            return match rule_endpoint_uri(rule, template, elem) {
                Ok(uri) => {
                    record_decision(
                        decisions,
                        elem,
                        DecisionStatus::Done,
                        Some(&rule.id),
                        &rule.notes,
                    );
                    vec![RouteStep::ToUri(uri)]
                }
                Err(unfilled) => {
                    record_decision(
                        decisions,
                        elem,
                        DecisionStatus::ManualReview,
                        Some(&rule.id),
                        &format!(
                            "{}. The route fails at this step until it is replaced",
                            unfilled.rationale(elem, rule, template)
                        ),
                    );
                    unfilled_step(elem, rule, &unfilled)
                }
            };
        }
        rule_id = Some(rule.id.as_str());
    }

    // Built-in processor mappings
    match (elem.namespace.as_str(), elem.name.as_str()) {
        // The value is a string, or an expression that is converted only
        // if it means the same in Camel whatever the payload is (see
        // `mel::convert_value`). An unconverted value stays in the step as
        // `Expression::Unconverted`; the emitter makes the route fail there.
        ("", "set-payload") => {
            let expression = crate::mel::convert_value(elem.attr("value").unwrap_or(""));
            record_value_decision(
                decisions,
                elem,
                rule_id,
                &expression,
                "set-payload -> setBody",
            );
            vec![RouteStep::SetBody { expression }]
        }
        ("", "set-variable") => {
            let name = elem.attr("variableName").unwrap_or("var").to_string();
            let expression = crate::mel::convert_value(elem.attr("value").unwrap_or(""));
            record_value_decision(
                decisions,
                elem,
                rule_id,
                &expression,
                "set-variable -> setProperty",
            );
            vec![RouteStep::SetProperty { name, expression }]
        }
        ("", "logger") | ("", "log") => {
            let raw = elem.attr("message").unwrap_or("");
            let level = match elem.attr("level").unwrap_or("INFO") {
                "DEBUG" => LogLevel::Debug,
                "WARN" | "WARNING" => LogLevel::Warn,
                "ERROR" => LogLevel::Error,
                "TRACE" => LogLevel::Trace,
                _ => LogLevel::Info,
            };
            // Embedded #[...] expressions become Camel Simple ${...}; if any
            // cannot be converted, keep the original text and flag it.
            let msg = if let Some(converted) = crate::mel::interpolate_mel(raw) {
                record_decision(
                    decisions,
                    elem,
                    DecisionStatus::Done,
                    rule_id,
                    "logger -> log",
                );
                converted
            } else {
                record_decision(
                    decisions,
                    elem,
                    DecisionStatus::ManualReview,
                    rule_id,
                    "logger -> log (message has an unconverted MEL expression)",
                );
                raw.to_string()
            };
            vec![RouteStep::Log {
                level,
                message: msg,
            }]
        }
        // Mule takes the first `when` whose expression is true, else the
        // `otherwise`; so does Camel's choice. Every branch is kept, in
        // order. A condition is converted only if it means the same in
        // Camel whatever the values are (see `mel::convert_condition`); one
        // that is not stays as `Expression::Unconverted`, which the emitter
        // writes as a predicate that fails when it is evaluated. A `when`
        // without expression is not converted either: nothing says what it
        // should match.
        //
        // A comparison of a variable is converted to a predicate on the
        // exchange property that is exact for the value the property
        // holds. Whether that is the value Mule's variable holds depends
        // on what sets the variable (see `variable_review`): if that is
        // not known to be the same, the predicate is emitted all the same
        // and the choice is flagged with what has to be checked.
        ("", "choice") => {
            let mut whens = Vec::new();
            let mut otherwise = None;
            let mut unconverted = Vec::new();
            let mut assumed = Vec::new();
            for child in &elem.children {
                if child.name == "when" {
                    let mut condition =
                        crate::mel::convert_condition(child.attr("expression").unwrap_or(""));
                    match &mut condition {
                        Expression::Unconverted { original, reason } => {
                            unconverted.push(format!("{original} ({reason})"));
                        }
                        Expression::PropertyEquals {
                            original,
                            name,
                            review,
                            ..
                        } => {
                            review.extend(variable_review(app, name));
                            if !review.is_empty() {
                                assumed.push(format!("{original} ({})", review.join("; ")));
                            }
                        }
                        _ => {}
                    }
                    let steps: Vec<RouteStep> = child
                        .children
                        .iter()
                        .flat_map(|c| map_processor(c, app, rules, decisions, deps))
                        .collect();
                    whens.push((condition, steps));
                } else if child.name == "otherwise" {
                    let steps: Vec<RouteStep> = child
                        .children
                        .iter()
                        .flat_map(|c| map_processor(c, app, rules, decisions, deps))
                        .collect();
                    otherwise = Some(steps);
                }
            }
            let mut review = Vec::new();
            if !unconverted.is_empty() {
                review.push(format!(
                    "{} of {} conditions are not converted. Each is emitted as a predicate \
                     that fails when it is evaluated, so a message that gets as far as that \
                     condition fails instead of taking a branch by guess: {}",
                    unconverted.len(),
                    whens.len(),
                    unconverted.join("; ")
                ));
            }
            if !assumed.is_empty() {
                review.push(format!(
                    "{} of {} conditions are converted to an exact comparison of the exchange \
                     property, which is Mule's result only on an assumption that has to be \
                     checked: {}",
                    assumed.len(),
                    whens.len(),
                    assumed.join("; ")
                ));
            }
            if review.is_empty() {
                record_decision(
                    decisions,
                    elem,
                    DecisionStatus::Done,
                    rule_id,
                    "choice -> choice",
                );
            } else {
                record_decision(
                    decisions,
                    elem,
                    DecisionStatus::ManualReview,
                    rule_id,
                    &format!("choice -> choice; review: {}", review.join(". ")),
                );
            }
            vec![RouteStep::Choice { whens, otherwise }]
        }
        // A scatter-gather sends the message to each of its routes at the
        // same time and collects what they return. It iterates nothing: a
        // split of the payload (what it used to be emitted as) is another
        // thing. It is not migrated; the route says so and fails there. The
        // steps of its routes follow, as the steps of an unconverted
        // foreach do.
        ("", "scatter-gather") => {
            let steps: Vec<RouteStep> = elem
                .children
                .iter()
                .flat_map(|c| map_processor(c, app, rules, decisions, deps))
                .collect();
            record_decision(
                decisions,
                elem,
                DecisionStatus::ManualReview,
                rule_id,
                "scatter-gather is not migrated: Mule sends the message to every route of a \
                 scatter-gather at the same time and collects their results, which is not a \
                 split of the payload (what used to be emitted for it). The route fails at this \
                 step until it is replaced; the usual Camel form is a multicast with an \
                 aggregation strategy",
            );
            let mut out = vec![
                RouteStep::RawDsl(
                    "TODO: review this scatter-gather, it is not migrated\n\
                     - Mule sends the message to every route of a scatter-gather at the same \
                     time and collects their results; that is not a split of the payload, which \
                     is what used to be emitted for it\n\
                     - the route fails at this step instead of going on without the routes; the \
                     usual Camel form is a multicast with an aggregation strategy\n\
                     - the steps of its routes follow it and are not reached"
                        .into(),
                ),
                RouteStep::ThrowException {
                    class: "UnsupportedOperationException".into(),
                    message: "scatter-gather not migrated".into(),
                },
            ];
            out.extend(steps);
            out
        }
        ("", "foreach") | ("", "split") => {
            map_iteration(elem, app, rules, decisions, deps, rule_id)
        }
        // A flow-ref runs its target as part of the calling flow, and what
        // the target does not handle itself goes to the caller's error
        // handler. Only the route of a sub-flow behaves like that (see
        // `map_sub_flow`), so only a flow-ref to a sub-flow is done.
        ("", "flow-ref") => {
            let name = elem.attr("name").unwrap_or("unknown").to_string();
            match app.flows.iter().find(|f| f.name == name) {
                Some(target) if target.is_sub_flow => record_decision(
                    decisions,
                    elem,
                    DecisionStatus::Done,
                    rule_id,
                    "flow-ref -> direct endpoint",
                ),
                // The target's route starts at the flow's own source, and it
                // keeps its error handler: it needs it for the flow's on-error
                // scopes, and with it the caller's onException clauses see
                // none of the flow's errors. Camel cannot have both on one
                // route, so this is left to a person.
                Some(_) => record_decision(
                    decisions,
                    elem,
                    DecisionStatus::ManualReview,
                    rule_id,
                    &format!(
                        "flow-ref -> direct:{name}; review: {name} is a <flow>, not a \
                         <sub-flow>. Its route does not consume from direct:{name} - add that \
                         consumer. It also keeps its own error handling: an error the flow does \
                         not handle itself (on-error-propagate, or no on-error scope that \
                         matches) fails the exchange without running the onException clauses of \
                         the calling route, while Mule hands it to the caller's error handler"
                    ),
                ),
                None => record_decision(
                    decisions,
                    elem,
                    DecisionStatus::ManualReview,
                    rule_id,
                    &format!(
                        "flow-ref -> direct:{name}; review: no sub-flow route named {name} is \
                         generated, so nothing consumes from direct:{name} and it is unknown \
                         whether errors of the target reach the onException clauses of the \
                         calling route"
                    ),
                ),
            }
            vec![RouteStep::ToUri(format!("direct:{}", name))]
        }
        ("", "transform") | ("ee", "transform") => {
            // DataWeave transform -> bean reference (LLM handles actual conversion)
            let dw_ref = elem
                .children
                .iter()
                .find(|c| c.name == "message" || c.name == "set-payload")
                .and_then(|c| c.text.as_ref())
                .cloned()
                .unwrap_or_else(|| "// TODO: manual DataWeave conversion".into());
            record_decision(
                decisions,
                elem,
                DecisionStatus::ManualReview,
                rule_id,
                "DataWeave transform requires manual or LLM-assisted conversion",
            );
            vec![RouteStep::RawDsl(format!(
                "// DataWeave: {}",
                dw_ref.lines().next().unwrap_or("")
            ))]
        }
        ("http", "request") => {
            let method = elem.attr("method").unwrap_or("GET");
            let path = elem.attr("path").unwrap_or("/");
            let url: Option<String> = elem.attr("url").map(|s| s.to_string()).or_else(|| {
                elem.resolved_config.as_ref().and_then(|c| {
                    c.children
                        .iter()
                        .find(|ch| ch.name == "request-connection")
                        .map(|conn| {
                            let host = conn.attr("host").unwrap_or("localhost");
                            let port = conn.attr("port").unwrap_or("80");
                            let proto = conn.attr("protocol").unwrap_or("HTTP");
                            format!("{}://{}:{}", proto.to_lowercase(), host, port)
                        })
                })
            });
            let base_url = url.unwrap_or_else(|| "http://localhost".to_string());
            record_decision(
                decisions,
                elem,
                DecisionStatus::Done,
                rule_id,
                "HTTP request -> http endpoint",
            );
            deps.push(MavenDependency {
                group_id: "org.apache.camel.quarkus".into(),
                artifact_id: "camel-quarkus-http".into(),
                version: None,
            });
            vec![RouteStep::ToUri(format!(
                "{}{}?httpMethod={}",
                base_url, path, method
            ))]
        }
        ("db", "select") | ("db", "insert") | ("db", "update") | ("db", "delete") => {
            let sql = elem.text.as_deref().unwrap_or("SELECT 1");
            record_decision(
                decisions,
                elem,
                DecisionStatus::Done,
                rule_id,
                &format!("db:{} -> sql endpoint", elem.name),
            );
            deps.push(MavenDependency {
                group_id: "org.apache.camel.quarkus".into(),
                artifact_id: "camel-quarkus-sql".into(),
                version: None,
            });
            vec![RouteStep::ToUri(format!(
                "sql:{}?dataSource=default",
                sql.trim()
            ))]
        }
        ("kafka", "publish") | ("kafka", "producer") => {
            let topic = elem.attr("topic").unwrap_or("default-topic");
            record_decision(
                decisions,
                elem,
                DecisionStatus::Done,
                rule_id,
                "Kafka publish -> kafka endpoint",
            );
            deps.push(MavenDependency {
                group_id: "org.apache.camel.quarkus".into(),
                artifact_id: "camel-quarkus-kafka".into(),
                version: None,
            });
            vec![RouteStep::ToUri(append_uri_params(
                format!("kafka:{}", topic),
                KAFKA_PRODUCER_PARAMS.iter().copied(),
                elem,
            ))]
        }
        ("jms", "publish") | ("jms", "producer") => {
            let dest = elem.attr("destination").unwrap_or("default-queue");
            record_decision(
                decisions,
                elem,
                DecisionStatus::Done,
                rule_id,
                "JMS publish -> jms endpoint",
            );
            deps.push(MavenDependency {
                group_id: "org.apache.camel.quarkus".into(),
                artifact_id: "camel-quarkus-jms".into(),
                version: None,
            });
            vec![RouteStep::ToUri(format!("jms:queue:{}", dest))]
        }
        ("file", "write") | ("sftp", "write") => {
            let dir = elem
                .attr("path")
                .or(elem.attr("directory"))
                .unwrap_or("/tmp/output");
            let proto = if elem.namespace == "sftp" {
                "sftp"
            } else {
                "file"
            };
            record_decision(
                decisions,
                elem,
                DecisionStatus::Done,
                rule_id,
                &format!("{} write -> {} endpoint", elem.namespace, proto),
            );
            if proto == "sftp" {
                deps.push(MavenDependency {
                    group_id: "org.apache.camel.quarkus".into(),
                    artifact_id: "camel-quarkus-ftp".into(),
                    version: None,
                });
            }
            vec![RouteStep::ToUri(format!("{}:{}", proto, dir))]
        }
        _ => {
            record_decision(
                decisions,
                elem,
                DecisionStatus::ManualReview,
                rule_id,
                &format!("No mapping for {} - needs manual review", qname),
            );
            vec![RouteStep::RawDsl(format!(
                "// TODO: manual mapping for {}",
                qname
            ))]
        }
    }
}

/// Exception class of a handler for every error: Mule's `ANY`, or an
/// on-error scope without `type`.
const ANY_EXCEPTION: &str = "java.lang.Exception";

/// Map a flow's `<error-handler>` to Camel exception clauses, one per
/// on-error scope.
///
/// * `on-error-continue` -> `onException(...).handled(true)`: the flow stops
///   at the failed processor, the scope's processors run and their result is
///   the flow's result, as if it had succeeded.
/// * `on-error-propagate` -> `onException(...).handled(false)`: the scope's
///   processors run and the error still reaches the caller.
/// * `type` is a comma-separated list of Mule error types. `ANY`, or no
///   `type`, is every error: `java.lang.Exception`, an exact mapping. Any
///   other known type becomes its nearest exception class (see
///   [`map_mule_error_type`]), which is an approximation and therefore
///   flagged. A type without known class contributes none: it is never
///   widened to `java.lang.Exception`, which would make the handler take
///   every error of the route.
/// * Mule takes the first scope that matches, in document order; Camel keeps
///   one clause per exception class and prefers the closest class. So a
///   class goes to the first scope that names it, and nothing goes to a
///   scope behind one that takes every error.
/// * `when` conditions are not converted; such a scope loses its classes,
///   because without the condition it would handle more than it did.
///
/// A handler left without exception class is emitted commented out. Only an
/// exact mapping is reported as done; everything else is flagged for manual
/// review, in the report and with a TODO in the generated clause.
fn map_error_handler(
    eh: &MuleElement,
    app: App<'_>,
    rules: &[Rule],
    decisions: &mut Vec<MappingDecision>,
    deps: &mut Vec<MavenDependency>,
) -> Vec<ExceptionHandler> {
    if let Some(reference) = eh.attr("ref") {
        record_decision(
            decisions,
            eh,
            DecisionStatus::ManualReview,
            None,
            &format!(
                "error-handler ref=\"{reference}\" points to a global error handler, which is \
                 not migrated - add its on-error scopes to this route as onException clauses"
            ),
        );
    }

    let mut handlers = Vec::new();
    // Exception classes that already went to an earlier scope.
    let mut claimed: Vec<String> = Vec::new();
    for child in &eh.children {
        if child.name != "on-error-propagate" && child.name != "on-error-continue" {
            continue;
        }
        let handled = child.name == "on-error-continue";
        let mut classes: Vec<String> = Vec::new();
        let mut notes: Vec<String> = Vec::new();

        let types: Vec<&str> = child
            .attr("type")
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect();
        if types.is_empty() || types.iter().any(|t| matches!(*t, "ANY" | "MULE:ANY")) {
            classes.push(ANY_EXCEPTION.to_string());
        } else {
            for mule_type in &types {
                let Some(mapping) = map_mule_error_type(mule_type) else {
                    notes.push(format!(
                        "{mule_type} has no known Camel exception class: add the exception \
                         the migrated route throws for it"
                    ));
                    continue;
                };
                notes.push(format!(
                    "{mule_type} is approximated by {}: {}",
                    mapping.class, mapping.caveat
                ));
                if !classes.iter().any(|c| c == mapping.class) {
                    classes.push(mapping.class.to_string());
                }
                if let Some(artifact_id) = mapping.extension {
                    deps.push(MavenDependency {
                        group_id: "org.apache.camel.quarkus".into(),
                        artifact_id: artifact_id.into(),
                        version: None,
                    });
                }
            }
        }

        if claimed.iter().any(|c| c == ANY_EXCEPTION) {
            if !classes.is_empty() {
                notes.push(
                    "an earlier on-error scope of this error handler takes every error, so \
                     Mule never runs this one"
                        .to_string(),
                );
            }
            classes.clear();
        } else {
            classes.retain(|class| {
                let free = !claimed.contains(class);
                if !free {
                    notes.push(format!(
                        "{class} already goes to an earlier on-error scope of this error \
                         handler: Mule takes the first scope that matches, Camel keeps one \
                         clause per exception class"
                    ));
                }
                free
            });
        }

        match child.attr("when").filter(|w| !w.trim().is_empty()) {
            Some(when) => {
                notes.push(format!(
                    "when=\"{}\" is not converted: the clause stays disabled until the \
                     condition is added as .onWhen(...) to {}",
                    when.trim(),
                    on_exception_signature(&classes)
                ));
                classes.clear();
            }
            None => claimed.extend(classes.iter().cloned()),
        }

        let mut steps: Vec<RouteStep> = Vec::new();
        if !notes.is_empty() {
            let mut todo = format!("TODO: review this handler ({})", describe_scope(child));
            for note in &notes {
                todo.push_str("\n- ");
                todo.push_str(note);
            }
            steps.push(RouteStep::RawDsl(todo));
        }
        steps.extend(
            child
                .children
                .iter()
                .flat_map(|c| map_processor(c, app, rules, decisions, deps)),
        );

        let clause = if classes.is_empty() {
            "onException clause emitted commented out".to_string()
        } else {
            format!("{}.handled({handled})", on_exception_signature(&classes))
        };
        if notes.is_empty() {
            record_decision(
                decisions,
                child,
                DecisionStatus::Done,
                None,
                &format!("{} -> {clause}", child.name),
            );
        } else {
            record_decision(
                decisions,
                child,
                DecisionStatus::ManualReview,
                None,
                &format!("{} -> {clause}; review: {}", child.name, notes.join("; ")),
            );
        }
        handlers.push(ExceptionHandler {
            exception_classes: classes,
            handled,
            steps,
        });
    }
    handlers
}

/// `onException(a.B.class, c.D.class)` for the given exception classes.
fn on_exception_signature(classes: &[String]) -> String {
    let literals: Vec<String> = classes.iter().map(|c| format!("{c}.class")).collect();
    format!("onException({})", literals.join(", "))
}

/// An on-error scope as written in the Mule XML, without its processors:
/// `on-error-continue type="HTTP:CONNECTIVITY"`.
fn describe_scope(scope: &MuleElement) -> String {
    let mut out = scope.name.clone();
    for key in ["type", "when"] {
        if let Some(value) = scope.attr(key) {
            out.push_str(&format!(" {key}=\"{}\"", value.trim()));
        }
    }
    out
}

/// The Java exception class nearest to a Mule error type.
struct ErrorTypeMapping {
    /// Fully qualified class name.
    class: &'static str,
    /// How the class differs from the Mule error type. There always is a
    /// difference: an exception class is not tied to one connector, and
    /// none of these classes covers exactly the failures of its error type.
    caveat: &'static str,
    /// The Camel Quarkus extension that brings the class, unless it is part
    /// of the JDK or of Camel's core API.
    extension: Option<&'static str>,
}

/// Nearest exception class for a namespaced Mule error type, as raised by
/// the Camel component its connector is mapped to. `None` for a type
/// without known counterpart (`ANY` is handled by the caller).
fn map_mule_error_type(mule_type: &str) -> Option<ErrorTypeMapping> {
    let (class, caveat, extension) = match mule_type {
        "HTTP:CONNECTIVITY" => (
            "java.net.ConnectException",
            "it covers a refused connection only; other connection failures (unknown host, \
             TLS, reset) are other java.io.IOException types",
            None,
        ),
        // Connect and response timeouts of Camel's HTTP producer.
        "HTTP:TIMEOUT" => (
            "java.net.SocketTimeoutException",
            "it also matches a socket timeout of any other endpoint of the route",
            None,
        ),
        "HTTP:UNAUTHORIZED" => (
            "org.apache.camel.http.base.HttpOperationFailedException",
            "it matches every failed HTTP status: narrow it with .onWhen(...) on \
             getStatusCode() == 401",
            Some("camel-quarkus-http"),
        ),
        "HTTP:FORBIDDEN" => (
            "org.apache.camel.http.base.HttpOperationFailedException",
            "it matches every failed HTTP status: narrow it with .onWhen(...) on \
             getStatusCode() == 403",
            Some("camel-quarkus-http"),
        ),
        "DB:CONNECTIVITY" | "DB:BAD_SQL_SYNTAX" => (
            "java.sql.SQLException",
            "it matches every SQL failure, not only this error type",
            None,
        ),
        "VALIDATION:INVALID_PAYLOAD" => (
            "org.apache.camel.ValidationException",
            "it is what Camel's validate() and validator endpoints throw: check how the \
             migrated route validates the payload",
            None,
        ),
        _ => return None,
    };
    Some(ErrorTypeMapping {
        class,
        caveat,
        extension,
    })
}

fn find_rule<'a>(rules: &'a [Rule], ns: &str, name: &str) -> Option<&'a Rule> {
    rules
        .iter()
        .find(|r| r.mule_ns == ns && r.mule_name == name)
}

/// Whether `elem` sets attribute `key` to something other than blank.
fn has_attr_value(elem: &MuleElement, key: &str) -> bool {
    elem.attr(key).is_some_and(|v| !v.trim().is_empty())
}

/// A piece of the template of a mapping rule: of its `camel_uri`, or of the
/// value of one of its `camel_params`.
#[derive(Debug, PartialEq, Eq)]
enum TemplatePart<'a> {
    /// Text that goes into the result as it is written.
    Text(&'a str),
    /// `{attr}` or `{config.attr}`: the value of an attribute of the Mule
    /// element, or of the element its `config-ref` names.
    Placeholder(&'a str),
}

/// Split the template of a mapping rule into text and placeholders.
///
/// * `{name}` is a placeholder.
/// * `{{key}}` is a Camel property placeholder and `${...}` a Simple
///   expression: Camel resolves them, and they are text here, braces
///   included.
/// * A brace that is not closed starts a placeholder that runs to the end
///   of the template, so that it does not reach a URI as text either.
fn template_parts(template: &str) -> Vec<TemplatePart<'_>> {
    let mut parts = Vec::new();
    // Where the text that is not yet in `parts` starts, and where the
    // search for the next brace goes on.
    let (mut text_start, mut pos) = (0, 0);
    while let Some(offset) = template[pos..].find('{') {
        let open = pos + offset;
        let rest = &template[open..];
        if rest.starts_with("{{") {
            if let Some(end) = rest.find("}}") {
                pos = open + end + 2;
                continue;
            }
        }
        if template[..open].ends_with('$') {
            if let Some(end) = closing_brace(rest) {
                pos = open + end + 1;
                continue;
            }
        }
        if text_start < open {
            parts.push(TemplatePart::Text(&template[text_start..open]));
        }
        let (name, next) = match rest.find('}') {
            Some(end) => (&rest[1..end], open + end + 1),
            None => (&rest[1..], template.len()),
        };
        parts.push(TemplatePart::Placeholder(name));
        (text_start, pos) = (next, next);
    }
    if text_start < template.len() {
        parts.push(TemplatePart::Text(&template[text_start..]));
    }
    parts
}

/// Where the brace that `text` starts with is closed, counting the braces
/// in between (`${header.{{name}}}`).
fn closing_brace(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (index, c) in text.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// The value a placeholder of a template stands for: attribute `name` of
/// the element or, for `config.<name>`, of the element its `config-ref`
/// names. `None` if there is no such attribute, or if it is blank.
fn placeholder_value<'a>(name: &str, elem: &'a MuleElement) -> Option<&'a str> {
    let value = match name.strip_prefix("config.") {
        Some(config_name) => elem.resolved_config.as_ref()?.attr(config_name)?,
        None => elem.attr(name)?,
    };
    (!value.trim().is_empty()).then_some(value)
}

/// A template that an element has not every value for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Unfilled {
    /// The placeholders without a value, as the template names them
    /// (`host`, `config.bootstrapServers`): each once, in the order of the
    /// template.
    missing: Vec<String>,
    /// The template with the values that are there filled in and `<name>`
    /// in the place of each of the others: what the result would look
    /// like, for a person to read. It is never written into a URI.
    partial: String,
}

impl Unfilled {
    /// The attributes that are missing, in words: `attribute query`,
    /// `attributes host, port`, `attribute bootstrapServers on its config
    /// (the element its config-ref names)`.
    fn missing_attributes(&self) -> String {
        let named = |names: &[&str]| {
            let noun = if names.len() == 1 {
                "attribute"
            } else {
                "attributes"
            };
            format!("{noun} {}", names.join(", "))
        };
        let (on_config, own): (Vec<&str>, Vec<&str>) = self
            .missing
            .iter()
            .map(|name| name.as_str())
            .partition(|name| name.starts_with("config."));
        let on_config: Vec<&str> = on_config
            .iter()
            .map(|name| name.strip_prefix("config.").unwrap_or(name))
            .collect();
        let mut out = Vec::new();
        if !own.is_empty() {
            out.push(named(&own));
        }
        if !on_config.is_empty() {
            out.push(format!(
                "{} on its config (the element its config-ref names)",
                named(&on_config)
            ));
        }
        out.join(" and no ")
    }

    /// Why `elem` is not migrated, for its row in the report.
    fn rationale(&self, elem: &MuleElement, rule: &Rule, template: &str) -> String {
        format!(
            "{} is not migrated: rule {} names the endpoint `{template}`, and the element has no \
             {}. Nothing is put in the place of a missing value: Mule may read it from a child \
             element or from the connection of the config, which a rule does not read, or have \
             a default for it",
            elem.qualified_name(),
            rule.id,
            self.missing_attributes()
        )
    }

    /// The same for the `TODO` in the route. The template is quoted as
    /// [`Unfilled::partial`]: no `{placeholder}` is written into the
    /// generated code, not even in a comment.
    fn note(&self, rule: &Rule) -> String {
        format!(
            "rule {} names the endpoint {} for it, and the element has no {}: nothing is put in \
             the place of a missing value (Mule may read it from a child element or from the \
             connection of the config, which a rule does not read, or have a default for it)",
            rule.id,
            self.partial,
            self.missing_attributes()
        )
    }
}

/// Expand the template of a mapping rule for `elem`: every placeholder is
/// replaced by its value (see [`placeholder_value`]), passed through
/// `convert`.
///
/// Whether a placeholder can be filled is decided here, from the template
/// and the element, and not by looking for braces in the result afterwards:
/// the value of an attribute may contain braces of its own (the URI
/// parameter in `path="/orders/{id}"`), and the text of the template may
/// (`{{key}}`, `${body}`). A value is written as it is and not expanded
/// again.
///
/// If a placeholder has no value there is no result, only what is missing
/// ([`Unfilled`]): the caller decides what that means, and cannot write a
/// placeholder into the generated code by accident.
fn expand_template(
    template: &str,
    elem: &MuleElement,
    convert: impl Fn(&str) -> String,
) -> std::result::Result<String, Unfilled> {
    let mut out = String::new();
    let mut missing: Vec<String> = Vec::new();
    for part in template_parts(template) {
        match part {
            TemplatePart::Text(text) => out.push_str(text),
            TemplatePart::Placeholder(name) => match placeholder_value(name, elem) {
                Some(value) => out.push_str(&convert(value)),
                None => {
                    out.push_str(&format!("<{name}>"));
                    if !missing.iter().any(|known| known == name) {
                        missing.push(name.to_string());
                    }
                }
            },
        }
    }
    if missing.is_empty() {
        Ok(out)
    } else {
        Err(Unfilled {
            missing,
            partial: out,
        })
    }
}

/// Expand the `camel_uri` template of a rule. Every placeholder in it is
/// needed: without a value for each of them there is no endpoint, and the
/// element is not migrated.
fn expand_uri_template(
    template: &str,
    elem: &MuleElement,
) -> std::result::Result<String, Unfilled> {
    expand_template(template, elem, str::to_string)
}

/// The endpoint URI a rule produces for `elem`: its URI template plus the
/// rule's `camel_params`. `Err` if the element has no value for a
/// placeholder of the URI template.
fn rule_endpoint_uri(
    rule: &Rule,
    template: &str,
    elem: &MuleElement,
) -> std::result::Result<String, Unfilled> {
    Ok(append_uri_params(
        expand_uri_template(template, elem)?,
        rule.camel_params
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
        elem,
    ))
}

/// The steps of a processor that has a rule and is not migrated, because
/// the element has no value for a placeholder of the rule's URI template.
///
/// Sending to the URI with the placeholder in it (what used to be emitted,
/// reported as done) is sending somewhere else, if the application starts
/// at all; leaving the step out would let the route go on without it. So
/// the route says what is missing (`TODO`) and fails when it gets there,
/// like a scatter-gather that is not migrated.
fn unfilled_step(elem: &MuleElement, rule: &Rule, unfilled: &Unfilled) -> Vec<RouteStep> {
    let qname = elem.qualified_name();
    vec![
        RouteStep::RawDsl(format!(
            "TODO: review this {qname}, it is not migrated\n\
             - {}\n\
             - the route fails at this step instead of sending to an endpoint that is not the \
             one of the Mule element; replace it with the converted step",
            unfilled.note(rule)
        )),
        RouteStep::ThrowException {
            class: "UnsupportedOperationException".into(),
            message: format!(
                "{qname} not migrated: missing {} (rule {})",
                unfilled.missing_attributes(),
                rule.id
            ),
        },
    ]
}

/// Give the route of every flow whose source is not migrated
/// ([`RouteEndpoint::Unmigrated`]) a `direct:` endpoint of its own to
/// consume from: `direct:<source element>-<flow>`.
///
/// Camel does not start an application in which two routes consume from
/// the same `direct:` endpoint, and nothing may send to the placeholder by
/// accident. So the name is not one that another route consumes from, nor
/// the name of a flow (a sub-flow consumes from `direct:<its name>`, a
/// flow-ref sends to `direct:<name of its target>`); a number is added to
/// it if it is.
fn name_unmigrated_sources(routes: &mut [CamelRoute]) {
    let mut taken: std::collections::HashSet<String> =
        routes.iter().map(|route| route.id.clone()).collect();
    taken.extend(routes.iter().filter_map(|route| match &route.source {
        RouteEndpoint::Uri(uri) => uri.strip_prefix("direct:").map(str::to_string),
        _ => None,
    }));
    for route in routes {
        let RouteEndpoint::Unmigrated { placeholder, .. } = &mut route.source else {
            continue;
        };
        let base = endpoint_name(&format!("{placeholder}-{}", route.id));
        *placeholder = take_name(&mut taken, base);
    }
}

/// The name of each flow as the name of an endpoint, in the order of
/// `flows`: for a source whose endpoint has a name that is not in the Mule
/// application, the timer or the Quartz trigger of a `scheduler`.
///
/// Every flow has a name of its own. The timer endpoints with one name
/// share one timer and its thread, and Camel wants the name of a Quartz
/// trigger to be unique; so two flows whose names are the same once they
/// are made safe for a URI (see [`endpoint_name`]) get a number.
fn source_names(flows: &[crate::ast::mule_ast::MuleFlow]) -> Vec<String> {
    let mut taken = std::collections::HashSet::new();
    flows
        .iter()
        .map(|flow| take_name(&mut taken, endpoint_name(&flow.name)))
        .collect()
}

/// `base`, or `base-2`, `base-3`, ... if that is taken. The name is taken
/// from then on.
fn take_name(taken: &mut std::collections::HashSet<String>, base: String) -> String {
    let mut name = base.clone();
    let mut number = 2;
    while !taken.insert(name.clone()) {
        name = format!("{base}-{number}");
        number += 1;
    }
    name
}

/// `text` as the name of a `direct:` endpoint: letters, digits, `.`, `_`
/// and `-` are kept, anything else (a flow may be named `get:\orders`)
/// becomes `-`, so that the name needs no escaping in a URI or in Java.
fn endpoint_name(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Append endpoint options to `uri` as a query string, skipping every option
/// whose value template cannot be resolved against `elem`.
fn append_uri_params<'a>(
    mut uri: String,
    params: impl IntoIterator<Item = (&'a str, &'a str)>,
    elem: &MuleElement,
) -> String {
    for (name, template) in params {
        if let Some(value) = expand_param_template(template, elem) {
            uri.push(if uri.contains('?') { '&' } else { '?' });
            uri.push_str(name);
            uri.push('=');
            uri.push_str(&value);
        }
    }
    uri
}

/// Expand the value template of an endpoint option (`camel_params`).
/// Returns `None` when the element has no value for a placeholder of the
/// template (or the result is empty): an option is something the endpoint
/// works without, so it simply drops out of the URI. Mule `${key}`
/// property placeholders in a value become Camel `{{key}}` placeholders.
fn expand_param_template(template: &str, elem: &MuleElement) -> Option<String> {
    expand_template(template, elem, mule_placeholders_to_camel)
        .ok()
        .filter(|value| !value.is_empty())
}

/// Rewrite Mule `${key}` property placeholders (the ones the normalizer could
/// not resolve at build time) as Camel `{{key}}` placeholders, which Camel
/// Quarkus resolves from `application.properties` / MicroProfile Config.
/// Camel does not interpret `${...}` in an endpoint URI.
fn mule_placeholders_to_camel(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        let Some(len) = rest[start..].find('}') else {
            break;
        };
        let key = &rest[start + 2..start + len];
        out.push_str(&rest[..start]);
        out.push_str("{{");
        out.push_str(key.strip_prefix("secure::").unwrap_or(key));
        out.push_str("}}");
        rest = &rest[start + len + 1..];
    }
    out.push_str(rest);
    out
}

/// What has to be reviewed about a comparison of variable `name`, which is
/// converted to a predicate on the exchange property `name`: nothing if
/// the application sets the variable from literals and from nothing else,
/// in places the generated routes run like Mule does. Then the property
/// holds a constant of the type Mule's variable has.
///
/// Otherwise the note says what the conversion assumed and names the
/// assignments it cannot vouch for (see [`variables::assignments`] for
/// what counts), or that there is none at all.
fn variable_review(app: App<'_>, name: &str) -> Option<String> {
    /// How many assignments a note lists before it only counts them.
    const LISTED: usize = 5;

    let assignments = variables::assignments(app.flows, app.globals, name);
    if assignments.is_empty() {
        return Some(format!(
            "converted assuming variable {name} holds a value this application set from a \
             literal, but no set-variable for {name} was found in it. Check what sets the \
             variable, and with which type"
        ));
    }
    let other: Vec<&str> = assignments
        .iter()
        .filter(|assignment| !assignment.literal)
        .map(|assignment| assignment.place.as_str())
        .collect();
    if other.is_empty() {
        return None;
    }
    let mut places = other[..other.len().min(LISTED)].join("; ");
    if other.len() > LISTED {
        places.push_str(&format!("; and {} more", other.len() - LISTED));
    }
    Some(format!(
        "converted assuming variable {name} holds a value this application set from a literal; \
         it is also set at: {places}. Check the comparison"
    ))
}

/// A Mule element that runs its steps for each element of a collection, as
/// a Camel `split`: a `foreach` (over its `collection`, the payload if it
/// has none) or a `split` (over its `expression`).
///
/// The expression is converted by [`crate::mel::convert_collection`]: the
/// payload and a variable to the body and the exchange property, on the
/// assumption that the value is a Java collection, which is what Camel's
/// split iterates; nothing else. It is never handed to Camel as written
/// (`simple("#[payload]")` is a constant for Simple: the steps ran once, for
/// that text). So the element is never reported as done:
///
/// * converted on the assumption: the split is emitted, with the
///   assumption and what [`foreach_differences`] finds in a `TODO`;
/// * not converted: the split is [`Expression::Unconverted`], which the
///   emitter writes as a step that throws, followed by the steps of the
///   scope. A `foreach` with a `batchSize` is not converted either: Mule
///   hands its steps lists of that many elements.
///
/// A `foreach` stops at the first element whose steps fail and hands the
/// error to the error handler; the split gets `stopOnException()` for that.
fn map_iteration(
    elem: &MuleElement,
    app: App<'_>,
    rules: &[Rule],
    decisions: &mut Vec<MappingDecision>,
    deps: &mut Vec<MavenDependency>,
    rule_id: Option<&str>,
) -> Vec<RouteStep> {
    let foreach = elem.name == "foreach";
    let attribute = if foreach { "collection" } else { "expression" };
    let original = elem.attr(attribute);
    let steps: Vec<RouteStep> = elem
        .children
        .iter()
        .flat_map(|c| map_processor(c, app, rules, decisions, deps))
        .collect();

    let (mut expression, assumption) = match original {
        Some(raw) => crate::mel::convert_collection(raw),
        // "collection: payload" is the documented default of a foreach.
        None if foreach => crate::mel::convert_collection("#[payload]"),
        None => (
            Expression::Unconverted {
                original: "(none)".into(),
                reason: "the split has no expression: nothing says what it iterates".into(),
            },
            None,
        ),
    };
    let mut review: Vec<String> = assumption.into_iter().collect();
    if foreach {
        if let Some(size) = elem.attr("batchSize").filter(|size| size.trim() != "1") {
            let why = format!(
                "the foreach has batchSize=\"{size}\": Mule hands the steps lists of that many \
                 elements, Camel's split hands over one element at a time and has no option \
                 that groups the elements of a collection"
            );
            if matches!(expression, Expression::Unconverted { .. }) {
                review.push(why);
            } else {
                // The assumption about the collection does not matter any more.
                review.clear();
                expression = Expression::Unconverted {
                    original: format!(
                        "{} with batchSize=\"{size}\"",
                        original.unwrap_or("payload (the default)")
                    ),
                    reason: why,
                };
            }
        }
        review.extend(foreach_differences(elem));
    } else {
        review.push(
            "split is not an element of Mule 4: it is taken as a scope that runs its steps for \
             each element of its expression. Check what it did in the application"
                .to_string(),
        );
    }

    let name = &elem.name;
    let mut rationale = format!("{name} -> split; review: ");
    match &expression {
        Expression::Unconverted { original, reason } => {
            rationale.push_str(&format!(
                "the {attribute} {original} is not converted ({reason}). The route fails at \
                 this step until it is replaced, and the steps of the {name} are not reached"
            ));
            for note in &review {
                rationale.push_str(". ");
                rationale.push_str(note);
            }
        }
        _ => rationale.push_str(&review.join(". ")),
    }
    record_decision(
        decisions,
        elem,
        DecisionStatus::ManualReview,
        rule_id,
        &rationale,
    );

    vec![RouteStep::Split {
        expression,
        parallel: !foreach && elem.attr("parallel") == Some("true"),
        stop_on_exception: foreach,
        aggregation_strategy: None,
        steps,
        source: SplitSource {
            element: name.clone(),
            attribute: attribute.to_string(),
            original: original.map(str::to_string),
            review,
        },
    }]
}

/// What the steps inside a `foreach` rely on that Camel's split does not
/// do as Mule's foreach does, for the `TODO` and the report. The steps are
/// emitted as they are; nothing is changed to make up for it.
///
/// * A variable set in the scope: Mule keeps it for the next element and
///   after the scope. The split runs the steps on a copy of the exchange
///   for each element, and a property set there is gone with the copy.
/// * `vars.counter` and `vars.rootMessage` (or the names the foreach gives
///   them): the split sets neither.
/// * A `flow-ref` in the scope: what the flow sets or reads is not
///   followed.
///
/// The payload after the scope needs no note: it is the payload from before
/// the scope in Mule, and the body from before the split in Camel.
fn foreach_differences(foreach: &MuleElement) -> Vec<String> {
    let mut notes = Vec::new();
    let set = variables::set_inside(foreach);
    if !set.is_empty() {
        notes.push(format!(
            "the steps set the variable{} {}: Mule keeps a variable that is set inside a \
             foreach for the next element and after the scope; Camel's split runs the steps on \
             a copy of the exchange for each element, so the exchange property is set neither \
             for the next element nor after the split",
            if set.len() == 1 { "" } else { "s" },
            set.join(", ")
        ));
    }
    for (attribute, default, holds, camel) in [
        (
            "counterVariableName",
            "counter",
            "the number of the element it is at",
            ". It sets CamelSplitIndex, which starts at 0",
        ),
        (
            "rootMessageVariableName",
            "rootMessage",
            "the message as it was before the scope",
            "",
        ),
    ] {
        let name = foreach.attr(attribute).unwrap_or(default);
        if variables::read_inside(foreach, name) {
            notes.push(format!(
                "the steps read vars.{name}, which Mule's foreach sets to {holds}: Camel's \
                 split does not set an exchange property {name}{camel}"
            ));
        }
    }
    let called = variables::flow_refs_inside(foreach);
    if !called.is_empty() {
        notes.push(format!(
            "the steps call {} (flow-ref): whether a variable is set there, or the counter or \
             the root message of the foreach is read, was not looked at",
            called.join(", ")
        ));
    }
    notes
}

/// The decision for a step that sets a value (`set-payload`,
/// `set-variable`): done if the value is converted, flagged if it is not.
fn record_value_decision(
    decisions: &mut Vec<MappingDecision>,
    elem: &MuleElement,
    rule_id: Option<&str>,
    value: &Expression,
    mapping: &str,
) {
    match value {
        Expression::Unconverted { original, reason } => record_decision(
            decisions,
            elem,
            DecisionStatus::ManualReview,
            rule_id,
            &format!(
                "{mapping}; review: the value {original} is not converted ({reason}). The \
                 route fails at this step until it is replaced"
            ),
        ),
        _ => record_decision(decisions, elem, DecisionStatus::Done, rule_id, mapping),
    }
}

fn record_decision(
    decisions: &mut Vec<MappingDecision>,
    elem: &MuleElement,
    status: DecisionStatus,
    rule_id: Option<&str>,
    rationale: &str,
) {
    decisions.push(MappingDecision {
        mule_element: elem.qualified_name(),
        source_file: String::new(),
        source_line: elem.line,
        flow_name: None,
        status,
        rule_id: rule_id.map(|s| s.to_string()),
        rationale: rationale.to_string(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::mule_ast::MuleFlow;

    fn elem(ns: &str, name: &str, attrs: &[(&str, &str)]) -> MuleElement {
        MuleElement {
            namespace: ns.into(),
            name: name.into(),
            attributes: attrs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            children: vec![],
            text: None,
            line: None,
            resolved_config: None,
        }
    }

    fn with_config(mut e: MuleElement, config: MuleElement) -> MuleElement {
        e.resolved_config = Some(Box::new(config));
        e
    }

    fn rules_from_yaml(yaml: &str) -> Vec<Rule> {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("rules.yaml"), yaml).unwrap();
        load_rules(dir.path()).unwrap()
    }

    /// `map_source` for the source of a flow named `flow`.
    fn map_source(
        elem: &MuleElement,
        rules: &[Rule],
        decisions: &mut Vec<MappingDecision>,
        deps: &mut Vec<MavenDependency>,
    ) -> RouteEndpoint {
        super::map_source(elem, "flow", rules, decisions, deps)
    }

    fn source_uri(e: &MuleElement, rules: &[Rule]) -> String {
        match map_source(e, rules, &mut Vec::new(), &mut Vec::new()) {
            RouteEndpoint::Uri(uri) => uri,
            other => panic!("expected a Uri source, got {:?}", other),
        }
    }

    fn to_uris(e: &MuleElement, rules: &[Rule]) -> Vec<String> {
        map_processor(e, App::default(), rules, &mut Vec::new(), &mut Vec::new())
            .into_iter()
            .map(|step| match step {
                RouteStep::ToUri(uri) => uri,
                other => panic!("expected a ToUri step, got {:?}", other),
            })
            .collect()
    }

    const PARAM_RULES: &str = r#"
mappings:
  - id: x-listener
    mule_ns: x
    mule_name: listener
    camel_uri: "x:{name}"
    camel_params:
      zeta: "{z}"
      alpha: "{config.a}"
  - id: x-send
    mule_ns: x
    mule_name: send
    camel_uri: "x:{name}?fixed=1"
    camel_params:
      zeta: "{z}"
"#;

    #[test]
    fn rule_camel_params_are_appended_in_declaration_order() {
        let rules = rules_from_yaml(PARAM_RULES);
        let e = with_config(
            elem("x", "listener", &[("name", "n"), ("z", "1")]),
            elem("x", "config", &[("a", "2")]),
        );
        assert_eq!(source_uri(&e, &rules), "x:n?zeta=1&alpha=2");
    }

    #[test]
    fn rule_camel_param_is_omitted_when_its_attribute_is_missing() {
        let rules = rules_from_yaml(PARAM_RULES);

        let bare = elem("x", "listener", &[("name", "n")]);
        assert_eq!(source_uri(&bare, &rules), "x:n");

        let only_config = with_config(bare, elem("x", "config", &[("a", "2")]));
        assert_eq!(source_uri(&only_config, &rules), "x:n?alpha=2");
    }

    #[test]
    fn rule_camel_params_extend_an_existing_query_string() {
        let rules = rules_from_yaml(PARAM_RULES);
        let e = elem("x", "send", &[("name", "n"), ("z", "1")]);
        assert_eq!(to_uris(&e, &rules), ["x:n?fixed=1&zeta=1"]);
    }

    #[test]
    fn rule_camel_param_turns_mule_placeholders_into_camel_placeholders() {
        let rules = rules_from_yaml(PARAM_RULES);
        let e = elem("x", "listener", &[("name", "n"), ("z", "${my.prop}")]);
        assert_eq!(source_uri(&e, &rules), "x:n?zeta={{my.prop}}");
    }

    #[test]
    fn rule_camel_param_keeps_a_literal_camel_placeholder() {
        let rules = rules_from_yaml(
            r#"
mappings:
  - id: y-send
    mule_ns: y
    mule_name: send
    camel_uri: "y:{name}"
    camel_params:
      brokers: "{{y.brokers}}"
"#,
        );
        let e = elem("y", "send", &[("name", "n")]);
        assert_eq!(to_uris(&e, &rules), ["y:n?brokers={{y.brokers}}"]);
    }

    #[test]
    fn mule_placeholders_become_camel_placeholders() {
        assert_eq!(
            mule_placeholders_to_camel("localhost:9092"),
            "localhost:9092"
        );
        assert_eq!(
            mule_placeholders_to_camel("${kafka.brokers}"),
            "{{kafka.brokers}}"
        );
        assert_eq!(
            mule_placeholders_to_camel("${host}:${port}/x"),
            "{{host}}:{{port}}/x"
        );
        // Mule's secure:: prefix has no Camel counterpart, and Camel would read
        // "{{secure::key}}" as key "secure" with default ":key".
        assert_eq!(mule_placeholders_to_camel("${secure::db.pw}"), "{{db.pw}}");
        // Not a placeholder: left alone.
        assert_eq!(
            mule_placeholders_to_camel("${unterminated"),
            "${unterminated"
        );
    }

    // ── Templates: placeholders the element has no value for ────────────

    fn missing(template: &str, e: &MuleElement) -> Vec<String> {
        expand_uri_template(template, e)
            .expect_err("a placeholder has no value")
            .missing
    }

    #[test]
    fn uri_template_is_filled_from_the_attributes_of_the_element() {
        let e = elem(
            "sftp",
            "write",
            &[
                ("host", "files.example.org"),
                ("port", "22"),
                ("path", "out/a.txt"),
            ],
        );
        assert_eq!(
            expand_uri_template("sftp:{host}:{port}/{path}", &e),
            Ok("sftp:files.example.org:22/out/a.txt".to_string())
        );
        // A template without placeholders needs nothing.
        assert_eq!(
            expand_uri_template(
                "infinispan:objectStore?operation=PUT",
                &elem("os", "store", &[])
            ),
            Ok("infinispan:objectStore?operation=PUT".to_string())
        );
    }

    /// What used to happen: the placeholder stayed in the URI
    /// (`sftp:{host}:{port}/out/a.txt`) and the caller could not tell.
    #[test]
    fn uri_template_names_every_placeholder_the_element_has_no_value_for() {
        let e = elem("sftp", "write", &[("path", "out/a.txt")]);
        let unfilled = expand_uri_template("sftp:{host}:{port}/{path}", &e).unwrap_err();
        assert_eq!(unfilled.missing, ["host", "port"]);
        // For a person to read: what is there is filled in, and nothing
        // in it is a `{placeholder}`.
        assert_eq!(unfilled.partial, "sftp:<host>:<port>/out/a.txt");

        // An element without attributes has a value for none of them.
        assert_eq!(
            missing("sftp:{host}:{port}/{path}", &elem("sftp", "write", &[])),
            ["host", "port", "path"]
        );
    }

    /// The options a rule writes into its URI template are part of the
    /// endpoint like the rest of it (`camel_params` are the options that
    /// may be left out).
    #[test]
    fn placeholder_in_the_query_of_a_uri_template_is_needed_like_any_other() {
        let template = "platform-http:{path}?httpMethodRestrict={allowedMethods}";
        let listener = elem("http", "listener", &[("path", "/orders")]);
        assert_eq!(missing(template, &listener), ["allowedMethods"]);
        assert_eq!(
            missing(
                "timer:scheduler?period={frequency}",
                &elem("", "scheduler", &[])
            ),
            ["frequency"]
        );
    }

    #[test]
    fn blank_attribute_does_not_fill_a_placeholder() {
        for blank in ["", " ", "\t"] {
            let e = elem("jms", "publish", &[("destination", blank)]);
            assert_eq!(
                missing("jms:queue:{destination}", &e),
                ["destination"],
                "{blank:?}"
            );
        }
    }

    #[test]
    fn placeholder_named_twice_is_missing_once() {
        let unfilled =
            expand_uri_template("x:{name}/{name}?id={id}", &elem("x", "send", &[])).unwrap_err();
        assert_eq!(unfilled.missing, ["name", "id"]);
        assert_eq!(unfilled.partial, "x:<name>/<name>?id=<id>");
    }

    /// `{{key}}` is resolved by Camel from the application's properties and
    /// `${...}` by Simple: neither is a placeholder of the template, whether
    /// or not the element happens to have an attribute of that name.
    #[test]
    fn camel_property_placeholders_and_simple_expressions_pass_through() {
        let template = "x:{name}?brokers={{key}}&fileName=${body}-${header.{{key}}}";
        for attrs in [
            vec![("name", "n")],
            vec![("name", "n"), ("key", "K"), ("body", "B")],
        ] {
            assert_eq!(
                expand_uri_template(template, &elem("x", "send", &attrs)),
                Ok("x:n?brokers={{key}}&fileName=${body}-${header.{{key}}}".to_string()),
                "{attrs:?}"
            );
        }
        // They are not what is missing either.
        assert_eq!(missing(template, &elem("x", "send", &[])), ["name"]);
    }

    /// The value of an attribute is written as it is. Braces in it are its
    /// own (a URI parameter of an HTTP listener): they are neither a
    /// placeholder that is filled from another attribute, nor one that is
    /// missing.
    #[test]
    fn value_with_braces_is_written_as_it_is_and_not_expanded_again() {
        let listener = elem(
            "http",
            "listener",
            &[
                ("path", "/orders/{id}/{allowedMethods}"),
                ("allowedMethods", "GET"),
                ("id", "7"),
            ],
        );
        assert_eq!(
            expand_uri_template(
                "platform-http:{path}?httpMethodRestrict={allowedMethods}",
                &listener
            ),
            Ok("platform-http:/orders/{id}/{allowedMethods}?httpMethodRestrict=GET".to_string())
        );
    }

    #[test]
    fn config_placeholder_in_a_uri_template_is_filled_from_the_resolved_config() {
        let template = "x://{config.host}:{config.port}/{name}";
        let bare = elem("x", "send", &[("name", "n"), ("host", "not-this-one")]);
        assert_eq!(missing(template, &bare), ["config.host", "config.port"]);

        let configured = with_config(bare, elem("x", "config", &[("host", "h"), ("port", " ")]));
        assert_eq!(missing(template, &configured), ["config.port"]);

        let complete = with_config(
            configured,
            elem("x", "config", &[("host", "h"), ("port", "22")]),
        );
        assert_eq!(
            expand_uri_template(template, &complete),
            Ok("x://h:22/n".to_string())
        );
    }

    /// A template with a brace that is not closed is a mistake in the rule.
    /// The brace must not reach the URI as text.
    #[test]
    fn brace_that_is_not_closed_never_reaches_the_uri() {
        let e = elem("x", "send", &[("name", "n")]);
        assert_eq!(missing("x:{name?fixed=1", &e), ["name?fixed=1"]);
        assert_eq!(missing("x:{name}?a={{key", &e), ["{key"]);
        assert_eq!(expand_uri_template("x:{name", &e), Ok("x:n".to_string()));
    }

    #[test]
    fn camel_param_with_a_placeholder_it_cannot_fill_drops_out_whole() {
        let e = elem("x", "send", &[("a", "1"), ("blank", " ")]);
        assert_eq!(expand_param_template("{a}", &e), Some("1".to_string()));
        assert_eq!(expand_param_template("{a}:{b}", &e), None);
        assert_eq!(expand_param_template("{blank}", &e), None);
        assert_eq!(expand_param_template("{a}-{blank}", &e), None);
        assert_eq!(expand_param_template("{config.a}", &e), None);
        // Text that Camel resolves is kept, with or without a placeholder.
        assert_eq!(
            expand_param_template("${header.CamelFileName}", &e),
            Some("${header.CamelFileName}".to_string())
        );
        assert_eq!(
            expand_param_template("{{prefix}}-{a}", &e),
            Some("{{prefix}}-1".to_string())
        );
    }

    fn shipped_rules() -> Vec<Rule> {
        load_rules(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../mappings"))
            .expect("load mappings/")
    }

    /// A `db:select` as Mule 4 writes it: the statement is in a child
    /// element. Rule `db-select` names `sql:{query}?dataSource=default`.
    fn db_select() -> MuleElement {
        let mut sql = elem("db", "sql", &[]);
        sql.text = Some("SELECT id FROM orders".into());
        let mut select = elem("db", "select", &[("config-ref", "Database_Config")]);
        select.children = vec![sql];
        select
    }

    /// The step used to be `.to("sql:{query}?dataSource=default")`, reported
    /// as done. It is not migrated: the route says so and fails there.
    #[test]
    fn processor_with_a_placeholder_it_cannot_fill_is_a_step_that_throws() {
        let mut deps = Vec::new();
        let mut decisions = Vec::new();
        let steps = map_processor(
            &db_select(),
            App::default(),
            &shipped_rules(),
            &mut decisions,
            &mut deps,
        );

        match &steps[..] {
            [RouteStep::RawDsl(todo), RouteStep::ThrowException { class, message }] => {
                let lines: Vec<&str> = todo.lines().collect();
                assert_eq!(lines[0], "TODO: review this db:select, it is not migrated");
                assert!(
                    lines[1].starts_with(
                        "- rule db-select names the endpoint sql:<query>?dataSource=default \
                         for it, and the element has no attribute query:"
                    ),
                    "{todo}"
                );
                assert!(
                    lines[2].starts_with("- the route fails at this step"),
                    "{todo}"
                );
                assert_eq!(lines.len(), 3, "{todo}");
                assert_eq!(class, "UnsupportedOperationException");
                assert_eq!(
                    message,
                    "db:select not migrated: missing attribute query (rule db-select)"
                );
                // What goes into the route class has no placeholder in it,
                // not even in a comment.
                assert!(!todo.contains('{') && !message.contains('{'), "{steps:?}");
            }
            other => panic!("expected a TODO and a step that throws, got {other:?}"),
        }

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(decisions[0].mule_element, "db:select");
        assert_eq!(decisions[0].status, DecisionStatus::ManualReview);
        assert_eq!(decisions[0].rule_id.as_deref(), Some("db-select"));
        let rationale = &decisions[0].rationale;
        assert!(
            rationale.starts_with(
                "db:select is not migrated: rule db-select names the endpoint \
                 `sql:{query}?dataSource=default`, and the element has no attribute query."
            ),
            "{rationale}"
        );
        assert!(
            rationale.ends_with("The route fails at this step until it is replaced"),
            "{rationale}"
        );
    }

    /// Every element of the same kind, wherever a rule is applied: several
    /// missing attributes are all named, in the message too.
    #[test]
    fn step_that_throws_names_every_missing_attribute() {
        let write = elem(
            "sftp",
            "write",
            &[("config-ref", "SFTP_Config"), ("path", "outbox/a.txt")],
        );
        let (steps, decisions) = steps_and_decisions(&write, &shipped_rules());
        assert!(
            matches!(
                &steps[..],
                [RouteStep::RawDsl(todo), RouteStep::ThrowException { message, .. }]
                    if todo.contains("sftp:<host>:<port>/outbox/a.txt")
                        && todo.contains("the element has no attributes host, port:")
                        && message == "sftp:write not migrated: missing attributes host, port \
                                       (rule sftp-write)"
            ),
            "{steps:?}"
        );
        assert_eq!(decisions[0].status, DecisionStatus::ManualReview);
    }

    /// A value on the config is named as such.
    #[test]
    fn step_that_throws_says_which_missing_attribute_is_one_of_the_config() {
        let rules = rules_from_yaml(
            r#"
mappings:
  - id: x-send
    mule_ns: x
    mule_name: send
    camel_uri: "x://{config.host}/{name}"
"#,
        );
        let (steps, decisions) = steps_and_decisions(&elem("x", "send", &[]), &rules);
        assert!(
            matches!(
                &steps[..],
                [RouteStep::RawDsl(todo), RouteStep::ThrowException { message, .. }]
                    if todo.contains("x://<config.host>/<name>")
                        && message == "x:send not migrated: missing attribute name and no \
                                       attribute host on its config (the element its \
                                       config-ref names) (rule x-send)"
            ),
            "{steps:?}"
        );
        assert_eq!(decisions[0].status, DecisionStatus::ManualReview);
    }

    /// The guard is about a value that is missing. An element that has
    /// every value its rule names is mapped as before.
    #[test]
    fn processor_with_a_value_for_every_placeholder_is_mapped_as_before() {
        let publish = elem("jms", "publish", &[("destination", "orders.out")]);
        let (steps, decisions) = steps_and_decisions(&publish, &shipped_rules());
        assert!(
            matches!(&steps[..], [RouteStep::ToUri(uri)] if uri == "jms:queue:orders.out"),
            "{steps:?}"
        );
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].status, DecisionStatus::Done);
        assert_eq!(decisions[0].rule_id.as_deref(), Some("jms-publish"));
    }

    /// A rule is applied to a processor at every depth: in a branch of a
    /// choice, in a foreach, in an on-error scope.
    #[test]
    fn nested_processor_with_a_placeholder_it_cannot_fill_is_a_step_that_throws_too() {
        let rules = shipped_rules();
        let throws = |steps: &[RouteStep]| {
            matches!(
                steps,
                [RouteStep::RawDsl(_), RouteStep::ThrowException { message, .. }]
                    if message.starts_with("db:select not migrated: ")
            )
        };

        let mut when = elem("", "when", &[("expression", "#[true]")]);
        when.children = vec![db_select()];
        let (steps, _) = steps_and_decisions(&choice(vec![when]), &rules);
        let (whens, _) = only_choice(steps);
        assert!(throws(&whens[0].1), "{whens:?}");

        let (steps, _) = steps_and_decisions(&foreach(&[], vec![db_select()]), &rules);
        let (_, _, in_split, _) = only_split(steps);
        assert!(throws(&in_split), "{in_split:?}");

        let mut scope = on_error("on-error-continue", &[]);
        scope.children = vec![db_select()];
        let mut decisions = Vec::new();
        let handlers = map_error_handler(
            &error_handler(vec![scope]),
            App::default(),
            &rules,
            &mut decisions,
            &mut Vec::new(),
        );
        assert!(throws(&handlers[0].steps), "{handlers:?}");
        let select = decisions_for(&decisions, "db:select");
        assert_eq!(select.len(), 1, "{decisions:?}");
        assert_eq!(select[0].status, DecisionStatus::ManualReview);
    }

    /// The source used to be `from("sftp:{host}:{port}/inbox")`, reported
    /// as done, and the application did not start. There is no step to fail
    /// at: the source is not migrated, and says so.
    #[test]
    fn source_with_a_placeholder_it_cannot_fill_is_not_migrated() {
        let listener = elem(
            "sftp",
            "listener",
            &[("config-ref", "SFTP_Config"), ("directory", "inbox")],
        );
        let mut decisions = Vec::new();
        let mut deps = Vec::new();
        let source = map_source(&listener, &shipped_rules(), &mut decisions, &mut deps);

        match &source {
            RouteEndpoint::Unmigrated { element, notes, .. } => {
                assert_eq!(element, "sftp:listener");
                assert_eq!(notes.len(), 1, "{notes:?}");
                assert!(
                    notes[0].starts_with(
                        "rule sftp-listener names the endpoint sftp:<host>:<port>/inbox for \
                         it, and the element has no attributes host, port:"
                    ),
                    "{notes:?}"
                );
                assert!(!notes[0].contains('{'), "{notes:?}");
            }
            other => panic!("expected a source that is not migrated, got {other:?}"),
        }
        assert!(source.uri().starts_with("direct:"), "{}", source.uri());

        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(decisions[0].mule_element, "sftp:listener");
        assert_eq!(decisions[0].status, DecisionStatus::ManualReview);
        assert_eq!(decisions[0].rule_id.as_deref(), Some("sftp-listener"));
        let rationale = &decisions[0].rationale;
        assert!(
            rationale.starts_with(
                "sftp:listener is not migrated: rule sftp-listener names the endpoint \
                 `sftp:{host}:{port}/{directory}`, and the element has no attributes host, port."
            ),
            "{rationale}"
        );
        assert!(
            rationale.contains("consumes from a direct: endpoint that nothing sends to"),
            "{rationale}"
        );
    }

    /// No value is made up for the missing one either: the built-in
    /// mappings behind the rules would take `/`, `60000`, `/tmp/input`.
    #[test]
    fn source_with_a_placeholder_it_cannot_fill_does_not_fall_back_to_a_made_up_value() {
        let rules = shipped_rules();
        for (source, missing) in [
            (
                elem("http", "listener", &[("allowedMethods", "GET")]),
                "attribute path",
            ),
            // The schedule of a scheduler is in its <scheduling-strategy>.
            (elem("", "scheduler", &[]), "scheduling-strategy"),
            (
                elem("file", "listener", &[("recursive", "true")]),
                "attribute directory",
            ),
        ] {
            let mut decisions = Vec::new();
            let mapped = map_source(&source, &rules, &mut decisions, &mut Vec::new());
            assert!(
                matches!(&mapped, RouteEndpoint::Unmigrated { notes, .. }
                    if notes[0].contains(&format!("the element has no {missing}:"))),
                "{mapped:?}"
            );
            assert_eq!(decisions.len(), 1, "{decisions:?}");
            assert_eq!(decisions[0].status, DecisionStatus::ManualReview);
        }
    }

    #[test]
    fn source_with_a_value_for_every_placeholder_is_mapped_as_before() {
        let rules = shipped_rules();
        let mut decisions = Vec::new();
        assert_eq!(
            source_uri(&http_listener(), &rules),
            "platform-http:/orders?httpMethodRestrict=GET"
        );
        map_source(&http_listener(), &rules, &mut decisions, &mut Vec::new());
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].status, DecisionStatus::Done);
        assert_eq!(decisions[0].rule_id.as_deref(), Some("http-listener"));
    }

    /// `allowedMethods` is not a value the endpoint needs: Mule accepts
    /// every method on a listener without it, and so does `platform-http`
    /// without `httpMethodRestrict`. The option drops out, and no method is
    /// made up for it (the built-in mapping behind the rule would take
    /// `GET`).
    #[test]
    fn http_listener_without_allowed_methods_is_the_endpoint_without_the_option() {
        let rules = shipped_rules();
        let listener = elem("http", "listener", &[("path", "/orders")]);
        let mut decisions = Vec::new();
        assert_eq!(source_uri(&listener, &rules), "platform-http:/orders");
        map_source(&listener, &rules, &mut decisions, &mut Vec::new());
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].status, DecisionStatus::Done);
        assert_eq!(decisions[0].rule_id.as_deref(), Some("http-listener"));
    }

    async fn map_flows_with_shipped_rules(flows: Vec<MuleFlow>) -> CamelProject {
        let project = MuleProject {
            name: "orders".into(),
            flows,
            configs: vec![],
            properties: Default::default(),
            globals: vec![],
        };
        map_project(&project, &shipped_rules(), None)
            .await
            .unwrap()
            .0
    }

    fn placeholder_of(camel: &CamelProject, route: &str) -> String {
        let route = camel.routes.iter().find(|r| r.id == route).unwrap();
        assert!(
            matches!(route.source, RouteEndpoint::Unmigrated { .. }),
            "{:?}",
            route.source
        );
        route.source.uri()
    }

    /// Camel does not start an application in which two routes consume
    /// from the same `direct:` endpoint ("Cannot add a 2nd consumer to the
    /// same endpoint"), and a flow-ref must not reach a placeholder.
    #[tokio::test]
    async fn every_flow_whose_source_is_not_migrated_consumes_from_an_endpoint_of_its_own() {
        let listener = || elem("sftp", "listener", &[("directory", "inbox")]);
        let camel = map_flows_with_shipped_rules(vec![
            flow("ordersFlow", false, vec![listener(), logger("orders")]),
            flow("pricesFlow", false, vec![listener(), logger("prices")]),
            // Names that are the same once they are made safe for a URI.
            flow("get:\\stock", false, vec![listener()]),
            flow("get:/stock", false, vec![listener()]),
            // A sub-flow that has the name a placeholder would get, called
            // twice so that it is a route of its own.
            flow("sftp-listener-callerFlow", true, vec![logger("shared")]),
            flow(
                "callerFlow",
                false,
                vec![
                    listener(),
                    elem("", "flow-ref", &[("name", "sftp-listener-callerFlow")]),
                    elem("", "flow-ref", &[("name", "sftp-listener-callerFlow")]),
                ],
            ),
        ])
        .await;

        assert_eq!(
            placeholder_of(&camel, "ordersFlow"),
            "direct:sftp-listener-ordersFlow"
        );
        assert_eq!(
            placeholder_of(&camel, "pricesFlow"),
            "direct:sftp-listener-pricesFlow"
        );
        assert_eq!(
            placeholder_of(&camel, "get:\\stock"),
            "direct:sftp-listener-get--stock"
        );
        assert_eq!(
            placeholder_of(&camel, "get:/stock"),
            "direct:sftp-listener-get--stock-2"
        );
        assert_eq!(
            placeholder_of(&camel, "callerFlow"),
            "direct:sftp-listener-callerFlow-2"
        );

        let consumed: Vec<String> = camel.routes.iter().map(|r| r.source.uri()).collect();
        let distinct: std::collections::BTreeSet<&String> = consumed.iter().collect();
        assert_eq!(distinct.len(), consumed.len(), "{consumed:?}");
    }

    /// The placeholder is a `direct:` endpoint: without the extension the
    /// application does not start ("No endpoint could be found for:
    /// direct://...").
    #[tokio::test]
    async fn source_that_is_not_migrated_brings_the_direct_component() {
        let camel = map_flows_with_shipped_rules(vec![flow(
            "ordersFlow",
            false,
            vec![
                elem("sftp", "listener", &[("directory", "inbox")]),
                logger("orders"),
            ],
        )])
        .await;
        assert!(
            camel
                .maven_dependencies
                .iter()
                .any(|d| d.artifact_id == "camel-quarkus-direct"),
            "{:?}",
            camel.maven_dependencies
        );
    }

    // ── direct: endpoints ───────────────────────────────────────────────

    fn flow(name: &str, is_sub_flow: bool, processors: Vec<MuleElement>) -> MuleFlow {
        MuleFlow {
            name: name.into(),
            is_sub_flow,
            source_file: "flows.xml".into(),
            processors,
            error_handlers: vec![],
        }
    }

    async fn dependencies_of(flows: Vec<MuleFlow>) -> Vec<String> {
        let project = MuleProject {
            name: "orders".into(),
            flows,
            configs: vec![],
            properties: Default::default(),
            globals: vec![],
        };
        let (camel, _) = map_project(&project, &[], None).await.unwrap();
        camel
            .maven_dependencies
            .into_iter()
            .map(|d| d.artifact_id)
            .collect()
    }

    fn http_listener() -> MuleElement {
        elem(
            "http",
            "listener",
            &[("path", "/orders"), ("allowedMethods", "GET")],
        )
    }

    #[tokio::test]
    async fn sub_flow_route_brings_the_direct_component() {
        // A sub-flow becomes from("direct:<name>"). Without the extension
        // the application fails to start: "No endpoint could be found for:
        // direct://<name>".
        let deps = dependencies_of(vec![flow(
            "enrichPayload",
            true,
            vec![elem("", "logger", &[("message", "enriched")])],
        )])
        .await;

        assert!(deps.iter().any(|d| d == "camel-quarkus-direct"), "{deps:?}");
    }

    #[tokio::test]
    async fn flow_ref_brings_the_direct_component() {
        // Also when it is nested in a scope or in an error handler.
        let mut choice = elem("", "choice", &[]);
        let mut when = elem("", "when", &[("expression", "#[true]")]);
        when.children = vec![elem("", "flow-ref", &[("name", "audit")])];
        choice.children = vec![when];
        let nested = flow("ordersFlow", false, vec![http_listener(), choice]);

        let mut handled = flow("pricesFlow", false, vec![http_listener()]);
        let mut scope = elem("", "on-error-propagate", &[]);
        scope.children = vec![elem("", "flow-ref", &[("name", "audit")])];
        handled.error_handlers = vec![error_handler(vec![scope])];

        for flows in [vec![nested], vec![handled]] {
            let deps = dependencies_of(flows).await;
            assert!(deps.iter().any(|d| d == "camel-quarkus-direct"), "{deps:?}");
        }
    }

    #[tokio::test]
    async fn project_without_direct_endpoint_does_not_get_the_direct_component() {
        let deps = dependencies_of(vec![flow(
            "ordersFlow",
            false,
            vec![http_listener(), elem("", "set-payload", &[("value", "ok")])],
        )])
        .await;

        assert!(
            !deps.iter().any(|d| d == "camel-quarkus-direct"),
            "{deps:?}"
        );
    }

    // ── flow-ref and the error handler of the caller ────────────────────

    async fn map_flows(flows: Vec<MuleFlow>) -> (CamelProject, Vec<MappingDecision>) {
        let project = MuleProject {
            name: "orders".into(),
            flows,
            configs: vec![],
            properties: Default::default(),
            globals: vec![],
        };
        map_project(&project, &[], None).await.unwrap()
    }

    /// A flow with an HTTP listener that calls `target` through a flow-ref
    /// and handles every error with an on-error-continue.
    fn caller_of(target: &str) -> MuleFlow {
        let mut caller = flow(
            "callerFlow",
            false,
            vec![http_listener(), elem("", "flow-ref", &[("name", target)])],
        );
        caller.error_handlers = vec![error_handler(vec![on_error("on-error-continue", &[])])];
        caller
    }

    fn decisions_for<'a>(
        decisions: &'a [MappingDecision],
        element: &str,
    ) -> Vec<&'a MappingDecision> {
        decisions
            .iter()
            .filter(|d| d.mule_element == element)
            .collect()
    }

    #[tokio::test]
    async fn flow_ref_to_a_sub_flow_is_done_and_its_route_has_no_handlers_of_its_own() {
        // The sub-flow's route is the one kind of route the emitter writes
        // without error handler (`RouteEndpoint::Direct`, no exception
        // handlers), so what fails in it reaches the caller's onException
        // clauses like it reaches the caller's error handler in Mule.
        let (camel, decisions) = map_flows(vec![
            caller_of("shared"),
            flow(
                "otherFlow",
                false,
                vec![http_listener(), elem("", "flow-ref", &[("name", "shared")])],
            ),
            flow(
                "shared",
                true,
                vec![elem("", "logger", &[("message", "in shared")])],
            ),
        ])
        .await;

        let shared = camel.routes.iter().find(|r| r.id == "shared").unwrap();
        assert!(
            matches!(&shared.source, RouteEndpoint::Direct(name) if name == "shared"),
            "{:?}",
            shared.source
        );
        assert!(shared.on_exceptions.is_empty());
        // Only a sub-flow becomes such a route.
        for route in camel.routes.iter().filter(|r| r.id != "shared") {
            assert!(
                matches!(route.source, RouteEndpoint::Uri(_)),
                "{}: {:?}",
                route.id,
                route.source
            );
        }

        let flow_refs = decisions_for(&decisions, "flow-ref");
        assert_eq!(flow_refs.len(), 2);
        for decision in flow_refs {
            assert_eq!(
                decision.status,
                DecisionStatus::Done,
                "{}",
                decision.rationale
            );
        }
        let scopes = decisions_for(&decisions, "on-error-continue");
        assert_eq!(scopes.len(), 1);
        assert_eq!(scopes[0].status, DecisionStatus::Done);
    }

    #[tokio::test]
    async fn flow_ref_to_a_flow_is_flagged_for_review() {
        // A flow called through flow-ref handles its own errors first, and
        // Mule hands what it propagates on to the caller's error handler.
        // The flow's route keeps its error handler (it needs it for its own
        // on-error scopes), and what that propagates does not reach the
        // caller's onException clauses. Nor does the route consume from
        // direct:<name>. So the flow-ref is not done.
        let mut with_handler = flow(
            "auditFlow",
            false,
            vec![elem("", "logger", &[("message", "audit")])],
        );
        with_handler.error_handlers =
            vec![error_handler(vec![on_error("on-error-propagate", &[])])];
        let with_source = flow(
            "auditFlow",
            false,
            vec![http_listener(), elem("", "logger", &[("message", "audit")])],
        );

        for target in [with_handler, with_source] {
            let (camel, decisions) = map_flows(vec![caller_of("auditFlow"), target]).await;

            let flow_refs = decisions_for(&decisions, "flow-ref");
            assert_eq!(flow_refs.len(), 1);
            assert_eq!(flow_refs[0].status, DecisionStatus::ManualReview);
            let rationale = &flow_refs[0].rationale;
            assert!(
                rationale.contains("auditFlow")
                    && rationale.contains("direct:auditFlow")
                    && rationale.contains("<flow>")
                    && rationale.contains("onException"),
                "{rationale}"
            );
            // The step is still emitted, and the called flow's route is not
            // turned into a route without error handler.
            let caller = camel.routes.iter().find(|r| r.id == "callerFlow").unwrap();
            assert!(
                matches!(&caller.steps[..], [RouteStep::ToUri(uri)] if uri == "direct:auditFlow"),
                "{:?}",
                caller.steps
            );
            let audit = camel.routes.iter().find(|r| r.id == "auditFlow").unwrap();
            assert!(
                matches!(audit.source, RouteEndpoint::Uri(_)),
                "{:?}",
                audit.source
            );
        }
    }

    #[tokio::test]
    async fn flow_ref_without_a_sub_flow_route_is_flagged_for_review() {
        // Nothing consumes from direct:<name>, and nothing can be said
        // about where the errors of the target go.
        let (_, decisions) = map_flows(vec![caller_of("elsewhere")]).await;

        let flow_refs = decisions_for(&decisions, "flow-ref");
        assert_eq!(flow_refs.len(), 1);
        assert_eq!(flow_refs[0].status, DecisionStatus::ManualReview);
        assert!(
            flow_refs[0].rationale.contains("direct:elsewhere"),
            "{}",
            flow_refs[0].rationale
        );
    }

    #[tokio::test]
    async fn flow_ref_in_an_error_handler_or_a_scope_is_judged_the_same_way() {
        let mut scope = on_error("on-error-continue", &[]);
        scope.children = vec![
            elem("", "flow-ref", &[("name", "shared")]),
            elem("", "flow-ref", &[("name", "auditFlow")]),
        ];
        let mut handled = flow("pricesFlow", false, vec![http_listener()]);
        handled.error_handlers = vec![error_handler(vec![scope])];

        let mut when = elem("", "when", &[("expression", "#[true]")]);
        when.children = vec![
            elem("", "flow-ref", &[("name", "shared")]),
            elem("", "flow-ref", &[("name", "auditFlow")]),
        ];
        let mut choice = elem("", "choice", &[]);
        choice.children = vec![when];
        let nested = flow("ordersFlow", false, vec![http_listener(), choice]);

        for caller in [handled, nested] {
            let (_, decisions) = map_flows(vec![
                caller,
                flow(
                    "shared",
                    true,
                    vec![elem("", "logger", &[("message", "in shared")])],
                ),
                flow(
                    "auditFlow",
                    false,
                    vec![http_listener(), elem("", "logger", &[("message", "audit")])],
                ),
            ])
            .await;

            let statuses: Vec<DecisionStatus> = decisions_for(&decisions, "flow-ref")
                .iter()
                .map(|d| d.status)
                .collect();
            assert_eq!(
                statuses,
                [DecisionStatus::Done, DecisionStatus::ManualReview]
            );
        }
    }

    // ── Error handlers ──────────────────────────────────────────────────

    /// `<error-handler>` holding the given on-error scopes.
    fn error_handler(scopes: Vec<MuleElement>) -> MuleElement {
        let mut eh = elem("", "error-handler", &[]);
        eh.children = scopes;
        eh
    }

    /// An on-error scope whose only processor sets the payload to `"fallback"`.
    fn on_error(name: &str, attrs: &[(&str, &str)]) -> MuleElement {
        let mut scope = elem("", name, attrs);
        scope.children = vec![elem("", "set-payload", &[("value", "fallback")])];
        scope
    }

    /// Map an error handler without rules: the handlers and the decisions
    /// recorded for the on-error scopes themselves (not for their processors).
    fn map_scopes(scopes: Vec<MuleElement>) -> (Vec<ExceptionHandler>, Vec<MappingDecision>) {
        let mut decisions = Vec::new();
        let handlers = map_error_handler(
            &error_handler(scopes),
            App::default(),
            &[],
            &mut decisions,
            &mut Vec::new(),
        );
        decisions.retain(|d| d.mule_element.starts_with("on-error-"));
        (handlers, decisions)
    }

    /// The review notes the mapper left in the handler for the generated code.
    fn review_notes(handler: &ExceptionHandler) -> String {
        handler
            .steps
            .iter()
            .filter_map(|s| match s {
                RouteStep::RawDsl(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn on_error_continue_is_handled_and_on_error_propagate_is_not() {
        let (handlers, decisions) = map_scopes(vec![
            on_error("on-error-continue", &[("type", "HTTP:TIMEOUT")]),
            on_error("on-error-propagate", &[]),
        ]);

        assert_eq!(handlers.len(), 2);
        assert!(handlers[0].handled, "on-error-continue -> handled(true)");
        assert!(!handlers[1].handled, "on-error-propagate -> handled(false)");
        assert_eq!(decisions.len(), 2);
    }

    #[test]
    fn handler_for_any_error_catches_every_exception_and_is_done() {
        // No type, ANY, or a list that contains ANY: every Mule error.
        for attrs in [
            &[][..],
            &[("type", "ANY")],
            &[("type", "MULE:ANY")],
            &[("type", " ")],
            &[("type", "HTTP:TIMEOUT, ANY")],
        ] {
            let (handlers, decisions) = map_scopes(vec![on_error("on-error-propagate", attrs)]);

            assert_eq!(
                handlers[0].exception_classes,
                ["java.lang.Exception"],
                "{attrs:?}"
            );
            assert_eq!(decisions[0].status, DecisionStatus::Done, "{attrs:?}");
            assert_eq!(review_notes(&handlers[0]), "", "{attrs:?}");
            assert!(
                matches!(handlers[0].steps[..], [RouteStep::SetBody { .. }]),
                "{attrs:?}: {:?}",
                handlers[0].steps
            );
        }
    }

    #[test]
    fn http_timeout_is_a_socket_timeout_not_a_refused_connection() {
        // A response timeout of Camel's HTTP producer is a
        // java.net.SocketTimeoutException; it is not a ConnectException.
        let (handlers, _) = map_scopes(vec![on_error(
            "on-error-continue",
            &[("type", "HTTP:TIMEOUT")],
        )]);

        assert_eq!(
            handlers[0].exception_classes,
            ["java.net.SocketTimeoutException"]
        );
    }

    #[test]
    fn error_type_list_becomes_one_exception_class_per_type() {
        let (handlers, decisions) = map_scopes(vec![on_error(
            "on-error-continue",
            &[("type", "HTTP:CONNECTIVITY, HTTP:TIMEOUT ,HTTP:UNAUTHORIZED")],
        )]);

        assert_eq!(handlers.len(), 1);
        assert_eq!(
            handlers[0].exception_classes,
            [
                "java.net.ConnectException",
                "java.net.SocketTimeoutException",
                "org.apache.camel.http.base.HttpOperationFailedException",
            ]
        );
        assert!(handlers[0].handled);
        assert_eq!(decisions.len(), 1);
    }

    #[test]
    fn error_types_with_the_same_exception_class_name_it_once() {
        let (handlers, _) = map_scopes(vec![on_error(
            "on-error-propagate",
            &[("type", "DB:CONNECTIVITY, DB:BAD_SQL_SYNTAX")],
        )]);

        assert_eq!(handlers[0].exception_classes, ["java.sql.SQLException"]);
    }

    #[test]
    fn connector_error_type_is_an_approximation_and_flagged_for_review() {
        // A Java exception class is never exactly a Mule error type: it is
        // not scoped to one connector and covers other failures as well, or
        // fewer. The clause is emitted, and flagged in report and code.
        for (mule_type, class) in [
            ("HTTP:CONNECTIVITY", "java.net.ConnectException"),
            ("HTTP:TIMEOUT", "java.net.SocketTimeoutException"),
            (
                "HTTP:UNAUTHORIZED",
                "org.apache.camel.http.base.HttpOperationFailedException",
            ),
            (
                "HTTP:FORBIDDEN",
                "org.apache.camel.http.base.HttpOperationFailedException",
            ),
            ("DB:CONNECTIVITY", "java.sql.SQLException"),
            ("DB:BAD_SQL_SYNTAX", "java.sql.SQLException"),
            (
                "VALIDATION:INVALID_PAYLOAD",
                "org.apache.camel.ValidationException",
            ),
        ] {
            let (handlers, decisions) =
                map_scopes(vec![on_error("on-error-continue", &[("type", mule_type)])]);

            assert_eq!(handlers[0].exception_classes, [class], "{mule_type}");
            assert_eq!(
                decisions[0].status,
                DecisionStatus::ManualReview,
                "{mule_type}"
            );
            assert!(
                decisions[0].rationale.contains(mule_type)
                    && decisions[0].rationale.contains(class),
                "{mule_type}: {}",
                decisions[0].rationale
            );
            let notes = review_notes(&handlers[0]);
            assert!(
                notes.contains("TODO") && notes.contains(mule_type),
                "{mule_type}: {notes:?}"
            );
            // The note comes first, the handler's processors follow.
            assert!(
                matches!(
                    handlers[0].steps[..],
                    [RouteStep::RawDsl(_), RouteStep::SetBody { .. }]
                ),
                "{mule_type}: {:?}",
                handlers[0].steps
            );
        }
    }

    #[test]
    fn http_status_error_type_brings_the_dependency_of_its_exception_class() {
        // HttpOperationFailedException is not on the classpath of a project
        // without camel-quarkus-http; the generated route would not compile.
        let mut deps = Vec::new();
        map_error_handler(
            &error_handler(vec![on_error(
                "on-error-continue",
                &[("type", "HTTP:FORBIDDEN")],
            )]),
            App::default(),
            &[],
            &mut Vec::new(),
            &mut deps,
        );

        assert!(
            deps.iter().any(|d| d.artifact_id == "camel-quarkus-http"),
            "{deps:?}"
        );
    }

    #[test]
    fn unknown_error_type_is_never_widened_to_every_exception() {
        // Falling back to java.lang.Exception would turn a handler for one
        // error type into one that swallows every failure of the route.
        let (handlers, decisions) = map_scopes(vec![on_error(
            "on-error-continue",
            &[("type", "FILE:FILE_NOT_FOUND")],
        )]);

        assert_eq!(handlers.len(), 1);
        assert!(
            handlers[0].exception_classes.is_empty(),
            "{:?}",
            handlers[0].exception_classes
        );
        assert!(handlers[0].handled);
        assert_eq!(decisions[0].status, DecisionStatus::ManualReview);
        assert!(
            decisions[0].rationale.contains("FILE:FILE_NOT_FOUND"),
            "{}",
            decisions[0].rationale
        );
        let notes = review_notes(&handlers[0]);
        assert!(
            notes.contains("TODO") && notes.contains("FILE:FILE_NOT_FOUND"),
            "{notes:?}"
        );
    }

    #[test]
    fn unknown_error_type_next_to_known_ones_keeps_the_known_classes() {
        let (handlers, decisions) = map_scopes(vec![on_error(
            "on-error-propagate",
            &[("type", "HTTP:TIMEOUT, APP:ORDER_REJECTED")],
        )]);

        assert_eq!(
            handlers[0].exception_classes,
            ["java.net.SocketTimeoutException"]
        );
        assert_eq!(decisions[0].status, DecisionStatus::ManualReview);
        assert!(
            decisions[0].rationale.contains("APP:ORDER_REJECTED"),
            "{}",
            decisions[0].rationale
        );
        assert!(review_notes(&handlers[0]).contains("APP:ORDER_REJECTED"));
    }

    #[test]
    fn when_condition_disables_the_handler_instead_of_being_dropped() {
        // Without its condition the clause would fire for every error.
        let condition = "#[error.description contains 'quota']";
        let (handlers, decisions) = map_scopes(vec![
            on_error("on-error-continue", &[("when", condition)]),
            on_error("on-error-propagate", &[]),
        ]);

        assert!(
            handlers[0].exception_classes.is_empty(),
            "{:?}",
            handlers[0].exception_classes
        );
        assert_eq!(decisions[0].status, DecisionStatus::ManualReview);
        assert!(
            decisions[0].rationale.contains("when"),
            "{}",
            decisions[0].rationale
        );
        assert!(review_notes(&handlers[0]).contains(condition));
        // A conditional handler does not take anything away from the
        // handlers after it.
        assert_eq!(handlers[1].exception_classes, ["java.lang.Exception"]);
        assert_eq!(decisions[1].status, DecisionStatus::Done);
    }

    #[test]
    fn first_matching_handler_wins_like_in_mule() {
        // Mule takes the first on-error scope that matches, in document
        // order. Camel keeps a single clause per exception class, so the
        // class goes to the first scope only.
        let (handlers, decisions) = map_scopes(vec![
            on_error("on-error-continue", &[("type", "HTTP:UNAUTHORIZED")]),
            on_error(
                "on-error-propagate",
                &[("type", "HTTP:FORBIDDEN, HTTP:TIMEOUT")],
            ),
            on_error("on-error-propagate", &[("type", "HTTP:FORBIDDEN")]),
        ]);

        assert_eq!(
            handlers[0].exception_classes,
            ["org.apache.camel.http.base.HttpOperationFailedException"]
        );
        assert_eq!(
            handlers[1].exception_classes,
            ["java.net.SocketTimeoutException"]
        );
        assert!(
            handlers[2].exception_classes.is_empty(),
            "{:?}",
            handlers[2].exception_classes
        );
        for (i, decision) in decisions.iter().enumerate().skip(1) {
            assert_eq!(decision.status, DecisionStatus::ManualReview, "scope {i}");
            assert!(
                decision
                    .rationale
                    .contains("org.apache.camel.http.base.HttpOperationFailedException"),
                "scope {i}: {}",
                decision.rationale
            );
        }
    }

    #[test]
    fn handler_after_a_catch_all_is_unreachable_and_not_emitted_as_active() {
        // In Mule the ANY scope takes every error; in Camel the more
        // specific clause would win. Keep Mule's outcome.
        let (handlers, decisions) = map_scopes(vec![
            on_error("on-error-propagate", &[("type", "ANY")]),
            on_error("on-error-continue", &[("type", "HTTP:TIMEOUT")]),
        ]);

        assert_eq!(handlers[0].exception_classes, ["java.lang.Exception"]);
        assert_eq!(decisions[0].status, DecisionStatus::Done);
        assert!(
            handlers[1].exception_classes.is_empty(),
            "{:?}",
            handlers[1].exception_classes
        );
        assert_eq!(decisions[1].status, DecisionStatus::ManualReview);
    }

    #[test]
    fn referenced_error_handler_is_flagged_not_dropped() {
        // <error-handler ref="..."/> points at a global handler that is not
        // migrated; the flow must not look as if it had no error handling.
        let reference = elem("", "error-handler", &[("ref", "globalErrorHandler")]);
        let mut decisions = Vec::new();
        let handlers = map_error_handler(
            &reference,
            App::default(),
            &[],
            &mut decisions,
            &mut Vec::new(),
        );

        assert!(handlers.is_empty());
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].mule_element, "error-handler");
        assert_eq!(decisions[0].status, DecisionStatus::ManualReview);
        assert!(
            decisions[0].rationale.contains("globalErrorHandler"),
            "{}",
            decisions[0].rationale
        );
    }

    // ── Kafka ───────────────────────────────────────────────────────────

    /// The rules shipped in `mappings/`, and no rules at all (built-in
    /// fallback): Kafka endpoints must come out the same either way.
    fn shipped_and_builtin_rules() -> [Vec<Rule>; 2] {
        let shipped = load_rules(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../mappings"))
            .expect("load mappings/");
        assert!(shipped.iter().any(|r| r.mule_ns == "kafka"));
        [shipped, Vec::new()]
    }

    fn kafka_config(element: &str, name: &str, bootstrap_servers: &str) -> MuleElement {
        elem(
            "kafka",
            element,
            &[("name", name), ("bootstrapServers", bootstrap_servers)],
        )
    }

    #[test]
    fn kafka_message_listener_is_a_consumer_with_brokers_and_group_id() {
        let listener = with_config(
            elem(
                "kafka",
                "message-listener",
                &[
                    ("config-ref", "Kafka_Consumer_config"),
                    ("topic", "orders.raw"),
                    ("groupId", "order-ingest-group"),
                ],
            ),
            kafka_config(
                "consumer-config",
                "Kafka_Consumer_config",
                "${kafka.brokers}",
            ),
        );

        for rules in shipped_and_builtin_rules() {
            let mut decisions = Vec::new();
            let mut deps = Vec::new();
            let source = map_source(&listener, &rules, &mut decisions, &mut deps);

            match source {
                RouteEndpoint::Uri(uri) => assert_eq!(
                    uri,
                    "kafka:orders.raw?brokers={{kafka.brokers}}&groupId=order-ingest-group"
                ),
                other => panic!("expected a Uri source, got {:?}", other),
            }
            assert_eq!(decisions.len(), 1);
            assert_eq!(decisions[0].status, DecisionStatus::Done);
            assert!(deps.iter().any(|d| d.artifact_id == "camel-quarkus-kafka"));
        }
    }

    /// `<kafka:consumer-config>` the way Kafka connector 4.x writes it: topic
    /// patterns, group ID and bootstrap servers all on the connection child.
    fn kafka_4x_consumer_config(name: &str) -> MuleElement {
        let mut bootstrap_servers = elem("kafka", "bootstrap-servers", &[]);
        bootstrap_servers.children = vec![elem(
            "kafka",
            "bootstrap-server",
            &[("value", "${kafka.brokers}")],
        )];
        let mut topic_patterns = elem("kafka", "topic-patterns", &[]);
        topic_patterns.children = vec![elem("kafka", "topic-pattern", &[("value", "orders.raw")])];
        let mut connection = elem(
            "kafka",
            "consumer-plaintext-connection",
            &[("groupId", "order-ingest-group")],
        );
        connection.children = vec![bootstrap_servers, topic_patterns];
        let mut config = elem("kafka", "consumer-config", &[("name", name)]);
        config.children = vec![connection];
        config
    }

    /// A message-listener the mapper cannot name a topic for: no `kafka:`
    /// source and no `Done`, whether or not the shipped rules are loaded.
    fn assert_message_listener_needs_manual_review(listener: &MuleElement) {
        for rules in shipped_and_builtin_rules() {
            let mut decisions = Vec::new();
            let mut deps = Vec::new();
            let source = map_source(listener, &rules, &mut decisions, &mut deps);

            match source {
                RouteEndpoint::Uri(uri) => assert_eq!(uri, "direct:kafka-message-listener"),
                other => panic!("expected a Uri source, got {:?}", other),
            }
            assert_eq!(decisions.len(), 1);
            assert_eq!(decisions[0].mule_element, "kafka:message-listener");
            assert_eq!(decisions[0].status, DecisionStatus::ManualReview);
            assert_eq!(decisions[0].rule_id, None);
            assert!(
                decisions[0].rationale.contains("no topic attribute"),
                "rationale should say what is missing: {}",
                decisions[0].rationale
            );
        }
    }

    #[test]
    fn kafka_4x_message_listener_without_topic_needs_manual_review() {
        // The real connector shape: the listener only has config-ref; the
        // subscription lives on the consumer-config's connection.
        let listener = with_config(
            elem(
                "kafka",
                "message-listener",
                &[("config-ref", "Kafka_Consumer_config")],
            ),
            kafka_4x_consumer_config("Kafka_Consumer_config"),
        );
        assert_message_listener_needs_manual_review(&listener);
    }

    #[test]
    fn kafka_message_listener_with_blank_topic_or_no_config_needs_manual_review() {
        let blank_topic = with_config(
            elem(
                "kafka",
                "message-listener",
                &[("config-ref", "c"), ("topic", " "), ("groupId", "g")],
            ),
            kafka_config("consumer-config", "c", "broker-1:9092"),
        );
        assert_message_listener_needs_manual_review(&blank_topic);

        let bare = elem("kafka", "message-listener", &[]);
        assert_message_listener_needs_manual_review(&bare);
    }

    #[test]
    fn kafka_publish_takes_brokers_from_its_config() {
        let publish = with_config(
            elem(
                "kafka",
                "publish",
                &[
                    ("config-ref", "Kafka_Producer_config"),
                    ("topic", "orders.validated"),
                ],
            ),
            kafka_config(
                "producer-config",
                "Kafka_Producer_config",
                "${kafka.brokers}",
            ),
        );

        for rules in shipped_and_builtin_rules() {
            assert_eq!(
                to_uris(&publish, &rules),
                ["kafka:orders.validated?brokers={{kafka.brokers}}"]
            );
        }
    }

    #[test]
    fn kafka_brokers_resolved_by_the_normalizer_are_emitted_literally() {
        let consumer = with_config(
            elem(
                "kafka",
                "consumer",
                &[("topic", "orders"), ("groupId", "g")],
            ),
            kafka_config("consumer-config", "c", "broker-1:9092,broker-2:9092"),
        );

        for rules in shipped_and_builtin_rules() {
            assert_eq!(
                source_uri(&consumer, &rules),
                "kafka:orders?brokers=broker-1:9092,broker-2:9092&groupId=g"
            );
        }
    }

    #[test]
    fn kafka_endpoints_without_config_or_group_stay_bare() {
        // Brokers and group then come from camel.component.kafka.* in
        // application.properties.
        let consumer = elem("kafka", "consumer", &[("topic", "orders-topic")]);
        let publish = elem("kafka", "publish", &[("topic", "orders-out")]);

        for rules in shipped_and_builtin_rules() {
            assert_eq!(source_uri(&consumer, &rules), "kafka:orders-topic");
            assert_eq!(to_uris(&publish, &rules), ["kafka:orders-out"]);
        }
    }

    // ── Expressions: choice, set-variable, set-payload ──────────────────

    fn steps_and_decisions(
        e: &MuleElement,
        rules: &[Rule],
    ) -> (Vec<RouteStep>, Vec<MappingDecision>) {
        steps_and_decisions_in(&[], e, rules)
    }

    /// Map `e` as a processor of an application with these flows.
    fn steps_and_decisions_in(
        flows: &[MuleFlow],
        e: &MuleElement,
        rules: &[Rule],
    ) -> (Vec<RouteStep>, Vec<MappingDecision>) {
        let app = App {
            flows,
            globals: &[],
        };
        let mut decisions = Vec::new();
        let steps = map_processor(e, app, rules, &mut decisions, &mut Vec::new());
        (steps, decisions)
    }

    /// `<when expression="...">` with one set-payload in it.
    fn when(expression: &str, payload: &str) -> MuleElement {
        let mut when = elem("", "when", &[("expression", expression)]);
        when.children = vec![elem("", "set-payload", &[("value", payload)])];
        when
    }

    fn otherwise(payload: &str) -> MuleElement {
        let mut otherwise = elem("", "otherwise", &[]);
        otherwise.children = vec![elem("", "set-payload", &[("value", payload)])];
        otherwise
    }

    fn choice(children: Vec<MuleElement>) -> MuleElement {
        let mut choice = elem("", "choice", &[]);
        choice.children = children;
        choice
    }

    type Branches = (Vec<(Expression, Vec<RouteStep>)>, Option<Vec<RouteStep>>);

    fn only_choice(steps: Vec<RouteStep>) -> Branches {
        match <[RouteStep; 1]>::try_from(steps) {
            Ok([RouteStep::Choice { whens, otherwise }]) => (whens, otherwise),
            other => panic!("expected one Choice step, got {other:?}"),
        }
    }

    /// The body constants a branch sets, to tell the branches apart.
    fn bodies(steps: &[RouteStep]) -> Vec<&str> {
        steps
            .iter()
            .map(|step| match step {
                RouteStep::SetBody {
                    expression: Expression::Constant(text),
                } => text.as_str(),
                other => panic!("expected setBody(constant), got {other:?}"),
            })
            .collect()
    }

    fn simple(s: &str) -> Expression {
        Expression::Simple(s.into())
    }

    fn is_unconverted(expression: &Expression, mule: &str) -> bool {
        matches!(expression, Expression::Unconverted { original, .. } if original == mule)
    }

    /// `vars.name == 'text'` as written in `mule`, with nothing to review.
    fn equals_text(mule: &str, name: &str, text: &str) -> Expression {
        Expression::PropertyEquals {
            original: mule.into(),
            name: name.into(),
            value: ComparedValue::Text(text.into()),
            negated: false,
            review: vec![],
        }
    }

    fn set_variable(name: &str, value: &str) -> MuleElement {
        elem(
            "",
            "set-variable",
            &[("variableName", name), ("value", value)],
        )
    }

    /// A flow that sets variable `name` from the literal string `value`:
    /// the application of a choice that compares that variable.
    fn flow_that_sets(name: &str, value: &str) -> MuleFlow {
        flow(
            "setupFlow",
            false,
            vec![http_listener(), set_variable(name, value)],
        )
    }

    #[test]
    fn choice_with_convertible_conditions_is_done() {
        let router = choice(vec![
            when("#[vars.type == 'A']", "a"),
            when("#[vars.type == 'B']", "b"),
            otherwise("default"),
        ]);
        let flows = [flow_that_sets("type", "A")];
        for rules in shipped_and_builtin_rules() {
            let (steps, decisions) = steps_and_decisions_in(&flows, &router, &rules);
            let (whens, otherwise) = only_choice(steps);

            assert_eq!(whens.len(), 2);
            assert_eq!(whens[0].0, equals_text("#[vars.type == 'A']", "type", "A"));
            assert_eq!(bodies(&whens[0].1), ["a"]);
            assert_eq!(whens[1].0, equals_text("#[vars.type == 'B']", "type", "B"));
            assert_eq!(bodies(&whens[1].1), ["b"]);
            assert_eq!(bodies(&otherwise.expect("otherwise branch")), ["default"]);

            let choice = decisions_for(&decisions, "choice");
            assert_eq!(choice.len(), 1, "{choice:?}");
            assert_eq!(choice[0].status, DecisionStatus::Done);
            assert_eq!(choice[0].rationale, "choice -> choice");
        }
    }

    /// A condition that is not converted keeps its branch (and every other
    /// branch), is never handed to Camel as an expression, and flags the
    /// choice. There is no row that still calls the choice done.
    #[test]
    fn choice_with_an_unconvertible_condition_is_flagged_and_keeps_every_branch() {
        let router = choice(vec![
            when("#[vars.type == 'A']", "a"),
            when("#[payload.type == 'B']", "b"),
            otherwise("default"),
        ]);
        let flows = [flow_that_sets("type", "A")];
        for rules in shipped_and_builtin_rules() {
            let (steps, decisions) = steps_and_decisions_in(&flows, &router, &rules);
            let (whens, otherwise) = only_choice(steps);

            assert_eq!(whens.len(), 2);
            assert_eq!(whens[0].0, equals_text("#[vars.type == 'A']", "type", "A"));
            assert_eq!(bodies(&whens[0].1), ["a"]);
            assert!(
                is_unconverted(&whens[1].0, "#[payload.type == 'B']"),
                "{:?}",
                whens[1].0
            );
            assert_eq!(bodies(&whens[1].1), ["b"]);
            assert_eq!(bodies(&otherwise.expect("otherwise branch")), ["default"]);

            let choice = decisions_for(&decisions, "choice");
            assert_eq!(choice.len(), 1, "{choice:?}");
            assert_eq!(choice[0].status, DecisionStatus::ManualReview);
            let rationale = &choice[0].rationale;
            assert!(rationale.contains("1 of 2 conditions"), "{rationale}");
            assert!(rationale.contains("#[payload.type == 'B']"), "{rationale}");
            assert!(!rationale.contains("#[vars.type == 'A']"), "{rationale}");
        }
    }

    // ── Comparison of a variable: what the variable holds ───────────────

    /// A flow `ordersFlow` with an HTTP listener, the steps `before`, and a
    /// choice with one `when` on `condition`.
    fn flow_with_choice(before: Vec<MuleElement>, condition: &str) -> MuleFlow {
        let mut processors = vec![http_listener()];
        processors.extend(before);
        processors.push(choice(vec![when(condition, "a"), otherwise("default")]));
        flow("ordersFlow", false, processors)
    }

    /// Map the application and return the condition of the first `when` of
    /// the choice of `ordersFlow`, and the decision of that choice.
    async fn condition_and_decision(flows: Vec<MuleFlow>) -> (Expression, MappingDecision) {
        let (camel, decisions) = map_flows(flows).await;
        let route = camel
            .routes
            .iter()
            .find(|r| r.id == "ordersFlow")
            .expect("route of ordersFlow");
        let condition = route
            .steps
            .iter()
            .find_map(|step| match step {
                RouteStep::Choice { whens, .. } => Some(whens[0].0.clone()),
                _ => None,
            })
            .expect("a choice in ordersFlow");
        // ordersFlow is mapped last, and its choice is the last choice.
        let decision = decisions_for(&decisions, "choice")
            .last()
            .copied()
            .expect("decision of the choice")
            .clone();
        (condition, decision)
    }

    /// The review notes of a converted comparison of variable `kind`.
    fn review_of(condition: &Expression) -> &[String] {
        match condition {
            Expression::PropertyEquals { name, review, .. } => {
                assert_eq!(name, "kind");
                review
            }
            other => panic!("expected a comparison of a property, got {other:?}"),
        }
    }

    fn scope(
        ns: &str,
        name: &str,
        attrs: &[(&str, &str)],
        children: Vec<MuleElement>,
    ) -> MuleElement {
        let mut scope = elem(ns, name, attrs);
        scope.children = children;
        scope
    }

    const KIND_IS_A: &str = "#[vars.kind == 'A']";

    /// The predicate compares the Java value of the exchange property. That
    /// is Mule's result if the property holds what the Mule variable holds,
    /// which is known when the application only ever sets the variable from
    /// a literal: `setProperty` with a constant of the same type.
    #[tokio::test]
    async fn comparison_of_a_variable_that_is_only_set_from_literals_is_done() {
        for value in ["A", "true", "42", "", "#['A']", "#[42]", "#[true]"] {
            let (condition, decision) = condition_and_decision(vec![flow_with_choice(
                vec![set_variable("kind", value)],
                KIND_IS_A,
            )])
            .await;
            assert_eq!(condition, equals_text(KIND_IS_A, "kind", "A"), "{value}");
            assert_eq!(decision.status, DecisionStatus::Done, "{value}");
            assert_eq!(decision.rationale, "choice -> choice", "{value}");
        }
    }

    /// Every assignment of the application counts, wherever it is: another
    /// flow, a sub-flow, a branch of a choice, an on-error scope that
    /// handles every error.
    #[tokio::test]
    async fn literal_assignments_anywhere_in_the_application_keep_the_comparison_done() {
        let mut elsewhere = flow(
            "otherFlow",
            false,
            vec![
                http_listener(),
                choice(vec![scope(
                    "",
                    "when",
                    &[("expression", "#[true]")],
                    vec![set_variable("kind", "B")],
                )]),
            ],
        );
        elsewhere.error_handlers = vec![error_handler(vec![scope(
            "",
            "on-error-continue",
            &[],
            vec![set_variable("kind", "#[0]")],
        )])];
        let shared = flow("shared", true, vec![set_variable("kind", "#['A']")]);
        // Referenced twice, so that the sub-flow stays a sub-flow.
        let callers = flow(
            "callerFlow",
            false,
            vec![
                http_listener(),
                elem("", "flow-ref", &[("name", "shared")]),
                elem("", "flow-ref", &[("name", "shared")]),
            ],
        );

        let (condition, decision) = condition_and_decision(vec![
            elsewhere,
            shared,
            callers,
            flow_with_choice(vec![], KIND_IS_A),
        ])
        .await;
        assert_eq!(condition, equals_text(KIND_IS_A, "kind", "A"));
        assert_eq!(
            decision.status,
            DecisionStatus::Done,
            "{}",
            decision.rationale
        );
    }

    /// Anything else that can set the variable may leave something in the
    /// exchange property that is not what Mule's variable holds (the raw
    /// body instead of the value Mule reads from it, the result of a
    /// transformation or of a connector that is not migrated, ...), or not
    /// set the property at all. The predicate is still emitted; the choice
    /// is flagged and says which assignment it is about.
    #[tokio::test]
    async fn comparison_is_flagged_when_something_else_than_a_literal_sets_the_variable() {
        let literal = || set_variable("kind", "A");
        let cases: Vec<(MuleElement, &str)> = vec![
            (
                set_variable("kind", "#[payload]"),
                "set-variable in flow otherFlow from #[payload]",
            ),
            (
                set_variable("kind", "#[vars.other]"),
                "set-variable in flow otherFlow from #[vars.other]",
            ),
            (
                set_variable("kind", "#[payload.id]"),
                "set-variable in flow otherFlow from #[payload.id]",
            ),
            (
                scope(
                    "ee",
                    "transform",
                    &[],
                    vec![scope(
                        "ee",
                        "variables",
                        &[],
                        vec![elem("ee", "set-variable", &[("variableName", "kind")])],
                    )],
                ),
                "ee:set-variable variableName=\"kind\" in flow otherFlow",
            ),
            (
                elem("http", "request", &[("path", "/x"), ("target", "kind")]),
                "http:request target=\"kind\" in flow otherFlow",
            ),
            (
                elem("x", "enrich", &[("targetVariable", "kind")]),
                "x:enrich targetVariable=\"kind\" in flow otherFlow",
            ),
            (
                elem("", "enricher", &[("target", "#[flowVars.kind]")]),
                "enricher target=\"#[flowVars.kind]\" in flow otherFlow",
            ),
            (
                elem("", "remove-variable", &[("variableName", "kind")]),
                "remove-variable in flow otherFlow",
            ),
            (
                scope("", "foreach", &[], vec![literal()]),
                "set-variable in flow otherFlow inside foreach",
            ),
            (
                scope("", "try", &[], vec![literal()]),
                "set-variable in flow otherFlow inside try",
            ),
            (
                elem(
                    "",
                    "set-variable",
                    &[
                        ("variableName", "kind"),
                        ("value", "3"),
                        ("mimeType", "application/json"),
                    ],
                ),
                "set-variable in flow otherFlow with mimeType=\"application/json\"",
            ),
            (
                elem(
                    "",
                    "set-variable",
                    &[("variableName", "${var.name}"), ("value", "A")],
                ),
                "set-variable variableName=\"${var.name}\" in flow otherFlow",
            ),
            (
                elem("", "flow-ref", &[("name", "elsewhere")]),
                "flow-ref to elsewhere in flow otherFlow",
            ),
        ];
        for (element, place) in cases {
            let other = flow("otherFlow", false, vec![http_listener(), element]);
            let (condition, decision) =
                condition_and_decision(vec![other, flow_with_choice(vec![literal()], KIND_IS_A)])
                    .await;

            let review = review_of(&condition);
            assert_eq!(review.len(), 1, "{place}: {review:?}");
            assert!(
                review[0].starts_with(
                    "converted assuming variable kind holds a value this application set from \
                     a literal; it is also set at: "
                ),
                "{place}: {review:?}"
            );
            assert!(review[0].contains(place), "{place}: {review:?}");

            assert_eq!(decision.status, DecisionStatus::ManualReview, "{place}");
            let rationale = &decision.rationale;
            assert!(rationale.contains("1 of 1 conditions"), "{rationale}");
            assert!(rationale.contains(KIND_IS_A), "{rationale}");
            assert!(rationale.contains(place), "{rationale}");
            assert!(!rationale.contains("not converted"), "{rationale}");
        }
    }

    /// An on-error scope for some error types only, or with a `when`, is
    /// emitted as an approximation or commented out: what it sets is not
    /// known to be set in the generated route.
    #[tokio::test]
    async fn literal_in_an_on_error_scope_that_is_not_migrated_exactly_does_not_count() {
        for attrs in [
            vec![("type", "HTTP:TIMEOUT")],
            vec![("when", "#[error.cause != null]")],
        ] {
            let mut other = flow("otherFlow", false, vec![http_listener()]);
            other.error_handlers = vec![error_handler(vec![scope(
                "",
                "on-error-continue",
                &attrs,
                vec![set_variable("kind", "A")],
            )])];
            let (condition, decision) = condition_and_decision(vec![
                other,
                flow_with_choice(vec![set_variable("kind", "A")], KIND_IS_A),
            ])
            .await;
            let review = review_of(&condition);
            assert_eq!(review.len(), 1, "{review:?}");
            assert!(
                review[0].contains("set-variable in flow otherFlow inside on-error-continue"),
                "{review:?}"
            );
            assert_eq!(decision.status, DecisionStatus::ManualReview);
        }
    }

    /// A global error handler is not migrated, so what it sets is not set
    /// by the generated routes - also when it is a literal.
    #[tokio::test]
    async fn literal_in_a_global_error_handler_does_not_count() {
        let handler = scope(
            "",
            "error-handler",
            &[("name", "globalHandler")],
            vec![scope(
                "",
                "on-error-continue",
                &[],
                vec![set_variable("kind", "A")],
            )],
        );
        let project = MuleProject {
            name: "orders".into(),
            flows: vec![flow_with_choice(vec![set_variable("kind", "A")], KIND_IS_A)],
            configs: vec![],
            properties: Default::default(),
            globals: vec![handler],
        };
        let (_, decisions) = map_project(&project, &[], None).await.unwrap();
        let choice = decisions_for(&decisions, "choice");
        assert_eq!(choice.len(), 1, "{choice:?}");
        assert_eq!(choice[0].status, DecisionStatus::ManualReview);
        assert!(
            choice[0]
                .rationale
                .contains("set-variable in global error-handler globalHandler"),
            "{}",
            choice[0].rationale
        );
    }

    #[tokio::test]
    async fn comparison_is_flagged_when_nothing_sets_the_variable() {
        let (condition, decision) = condition_and_decision(vec![
            flow(
                "otherFlow",
                false,
                vec![http_listener(), set_variable("other", "A")],
            ),
            flow_with_choice(vec![], KIND_IS_A),
        ])
        .await;
        let review = review_of(&condition);
        assert_eq!(review.len(), 1, "{review:?}");
        assert!(
            review[0].contains("no set-variable for kind was found"),
            "{review:?}"
        );
        assert_eq!(decision.status, DecisionStatus::ManualReview);
        assert!(
            decision.rationale.contains(KIND_IS_A),
            "{}",
            decision.rationale
        );
    }

    /// A foreach sets `counter` and `rootMessage` (or the names it is
    /// given) without a set-variable.
    #[tokio::test]
    async fn variables_a_foreach_sets_are_not_literals() {
        /// The decision of a choice on `condition`, in an application
        /// that sets `variable` from a literal and has `foreach` elsewhere.
        async fn mapped(foreach: MuleElement, variable: &str, condition: &str) -> MappingDecision {
            let (_, decisions) = map_flows(vec![
                flow("otherFlow", false, vec![http_listener(), foreach]),
                flow_with_choice(vec![set_variable(variable, "#[1]")], condition),
            ])
            .await;
            decisions_for(&decisions, "choice")
                .last()
                .copied()
                .expect("decision of the choice")
                .clone()
        }
        let condition = "#[vars.counter == 1]";

        let decision = mapped(elem("", "foreach", &[]), "counter", condition).await;
        assert_eq!(decision.status, DecisionStatus::ManualReview);
        assert!(
            decision.rationale.contains("foreach in flow otherFlow"),
            "{}",
            decision.rationale
        );

        // Renamed: `counter` is an ordinary variable, `i` is the counter.
        let renamed = || elem("", "foreach", &[("counterVariableName", "i")]);
        let decision = mapped(renamed(), "counter", condition).await;
        assert_eq!(
            decision.status,
            DecisionStatus::Done,
            "{}",
            decision.rationale
        );
        let decision = mapped(renamed(), "i", "#[vars.i == 1]").await;
        assert_eq!(decision.status, DecisionStatus::ManualReview);
        assert!(
            decision
                .rationale
                .contains("foreach counterVariableName=\"i\" in flow otherFlow"),
            "{}",
            decision.rationale
        );
    }

    /// `flowVars` is Mule 3: the note of the conversion flags the choice,
    /// also when only literals set the variable.
    #[tokio::test]
    async fn comparison_on_flow_vars_is_flagged() {
        let raw = "#[flowVars.kind == 'A']";
        let (condition, decision) =
            condition_and_decision(vec![flow_with_choice(vec![set_variable("kind", "A")], raw)])
                .await;
        let review = review_of(&condition);
        assert_eq!(review.len(), 1, "{review:?}");
        assert!(review[0].contains("flowVars"), "{review:?}");
        assert_eq!(decision.status, DecisionStatus::ManualReview);
        assert!(decision.rationale.contains(raw), "{}", decision.rationale);
    }

    /// Unconverted conditions and conditions that rest on an assumption are
    /// reported side by side; a condition that is simply right is not
    /// mentioned.
    #[tokio::test]
    async fn choice_reports_unconverted_and_assumed_conditions_and_no_others() {
        let router = choice(vec![
            when(KIND_IS_A, "a"),
            when("#[payload.type == 'B']", "b"),
            when("#[vars.unset != null]", "c"),
        ]);
        let (_, decisions) = map_flows(vec![flow(
            "ordersFlow",
            false,
            vec![http_listener(), set_variable("kind", "A"), router],
        )])
        .await;
        let choice = decisions_for(&decisions, "choice");
        assert_eq!(choice.len(), 1, "{choice:?}");
        assert_eq!(choice[0].status, DecisionStatus::ManualReview);
        let rationale = &choice[0].rationale;
        assert!(
            rationale.contains("1 of 3 conditions are not converted"),
            "{rationale}"
        );
        assert!(rationale.contains("#[payload.type == 'B']"), "{rationale}");
        assert!(
            rationale.contains("1 of 3 conditions are converted to an exact comparison"),
            "{rationale}"
        );
        assert!(rationale.contains("#[vars.unset != null]"), "{rationale}");
        assert!(!rationale.contains(KIND_IS_A), "{rationale}");
    }

    #[test]
    fn choice_without_otherwise_has_no_otherwise_branch() {
        let router = choice(vec![when("#[vars.type == 'A']", "a")]);
        let (steps, _) = steps_and_decisions(&router, &[]);
        let (whens, otherwise) = only_choice(steps);
        assert_eq!(whens.len(), 1);
        assert!(otherwise.is_none());
    }

    /// A `when` without expression used to become a branch that always
    /// matches. What it should match is unknown: not converted.
    #[test]
    fn when_without_expression_is_not_made_to_match_always() {
        let mut when = elem("", "when", &[]);
        when.children = vec![elem("", "set-payload", &[("value", "a")])];
        let (steps, decisions) = steps_and_decisions(&choice(vec![when]), &[]);
        let (whens, _) = only_choice(steps);
        assert!(is_unconverted(&whens[0].0, ""), "{:?}", whens[0].0);
        assert_eq!(
            decisions_for(&decisions, "choice")[0].status,
            DecisionStatus::ManualReview
        );
    }

    /// The decision of the one step `element` maps to: its expression, and
    /// the property name for a set-variable.
    fn set_step(
        element: &MuleElement,
        rules: &[Rule],
    ) -> (Option<String>, Expression, Vec<MappingDecision>) {
        let (steps, decisions) = steps_and_decisions(element, rules);
        match <[RouteStep; 1]>::try_from(steps) {
            Ok([RouteStep::SetProperty { name, expression }]) => {
                (Some(name), expression, decisions)
            }
            Ok([RouteStep::SetBody { expression }]) => (None, expression, decisions),
            other => panic!("expected one setProperty or setBody step, got {other:?}"),
        }
    }

    #[test]
    fn set_variable_with_an_expression_reads_it_from_the_exchange() {
        for (value, expected) in [
            ("#[payload]", simple("${body}")),
            ("#[vars.other]", simple("${exchangeProperty.other}")),
            ("#[42]", Expression::Literal("42".into())),
            ("#['text']", Expression::Constant("text".into())),
        ] {
            let set = elem(
                "",
                "set-variable",
                &[("variableName", "original"), ("value", value)],
            );
            for rules in shipped_and_builtin_rules() {
                let (name, expression, decisions) = set_step(&set, &rules);
                assert_eq!(name.as_deref(), Some("original"));
                assert_eq!(expression, expected, "{value}");
                assert_eq!(decisions.len(), 1, "{decisions:?}");
                assert_eq!(decisions[0].status, DecisionStatus::Done);
            }
        }
    }

    #[test]
    fn set_variable_with_a_literal_is_a_string_constant() {
        let set = elem(
            "",
            "set-variable",
            &[("variableName", "enriched"), ("value", "true")],
        );
        for rules in shipped_and_builtin_rules() {
            let (name, expression, decisions) = set_step(&set, &rules);
            assert_eq!(name.as_deref(), Some("enriched"));
            assert_eq!(expression, Expression::Constant("true".into()));
            assert_eq!(decisions.len(), 1, "{decisions:?}");
            assert_eq!(decisions[0].status, DecisionStatus::Done);
        }
    }

    #[test]
    fn set_variable_with_an_unconvertible_expression_is_flagged() {
        let set = elem(
            "",
            "set-variable",
            &[("variableName", "id"), ("value", "#[payload.id]")],
        );
        for rules in shipped_and_builtin_rules() {
            let (name, expression, decisions) = set_step(&set, &rules);
            assert_eq!(name.as_deref(), Some("id"));
            assert!(
                is_unconverted(&expression, "#[payload.id]"),
                "{expression:?}"
            );
            assert_eq!(decisions.len(), 1, "{decisions:?}");
            assert_eq!(decisions[0].status, DecisionStatus::ManualReview);
            assert!(
                decisions[0].rationale.contains("#[payload.id]"),
                "{}",
                decisions[0].rationale
            );
        }
    }

    #[test]
    fn set_payload_with_an_expression_a_literal_and_an_unconvertible_expression() {
        for (value, expected, status) in [
            (
                "#[vars.original]",
                Some(simple("${exchangeProperty.original}")),
                DecisionStatus::Done,
            ),
            ("#[payload]", Some(simple("${body}")), DecisionStatus::Done),
            (
                "Routed to handler A",
                Some(Expression::Constant("Routed to handler A".into())),
                DecisionStatus::Done,
            ),
            ("#[now()]", None, DecisionStatus::ManualReview),
            (
                "#[output application/json --- {a: payload.b}]",
                None,
                DecisionStatus::ManualReview,
            ),
        ] {
            let set = elem("", "set-payload", &[("value", value)]);
            for rules in shipped_and_builtin_rules() {
                let (name, expression, decisions) = set_step(&set, &rules);
                assert_eq!(name, None);
                match &expected {
                    Some(expected) => assert_eq!(&expression, expected, "{value}"),
                    None => assert!(is_unconverted(&expression, value), "{expression:?}"),
                }
                assert_eq!(decisions.len(), 1, "{decisions:?}");
                assert_eq!(decisions[0].status, status, "{value}");
                if status == DecisionStatus::ManualReview {
                    assert!(
                        decisions[0].rationale.contains(value),
                        "{}",
                        decisions[0].rationale
                    );
                }
            }
        }
    }

    /// A rule without URI template (`set-payload`, `choice-router`, ...)
    /// only names the Camel construct; the built-in mapping does the work.
    /// The element gets one decision, under the rule's id, with the status
    /// the built-in mapping found - not a second row that says "done".
    #[test]
    fn rule_without_uri_template_does_not_add_a_done_row_of_its_own() {
        let [shipped, _] = shipped_and_builtin_rules();

        let set = elem("", "set-payload", &[("value", "#[now()]")]);
        let (_, decisions) = steps_and_decisions(&set, &shipped);
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(decisions[0].rule_id.as_deref(), Some("set-payload"));
        assert_eq!(decisions[0].status, DecisionStatus::ManualReview);

        let set = elem("", "set-payload", &[("value", "ok")]);
        let (_, decisions) = steps_and_decisions(&set, &shipped);
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(decisions[0].rule_id.as_deref(), Some("set-payload"));
        assert_eq!(decisions[0].status, DecisionStatus::Done);

        // A rule with URI template still decides on its own.
        let rules = rules_from_yaml(PARAM_RULES);
        let send = elem("x", "send", &[("name", "n")]);
        let (_, decisions) = steps_and_decisions(&send, &rules);
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(decisions[0].rule_id.as_deref(), Some("x-send"));
        assert_eq!(decisions[0].status, DecisionStatus::Done);
    }

    // ── foreach, split, scatter-gather ──────────────────────────────────

    fn foreach(attrs: &[(&str, &str)], children: Vec<MuleElement>) -> MuleElement {
        let mut foreach = elem("", "foreach", attrs);
        foreach.children = children;
        foreach
    }

    fn logger(message: &str) -> MuleElement {
        elem("", "logger", &[("message", message)])
    }

    /// The parts of the one split `steps` consists of: its expression,
    /// whether it stops at the first failure, its steps and where it comes
    /// from.
    fn only_split(steps: Vec<RouteStep>) -> (Expression, bool, Vec<RouteStep>, SplitSource) {
        match <[RouteStep; 1]>::try_from(steps) {
            Ok(
                [RouteStep::Split {
                    expression,
                    stop_on_exception,
                    steps,
                    source,
                    ..
                }],
            ) => (expression, stop_on_exception, steps, source),
            other => panic!("expected one Split step, got {other:?}"),
        }
    }

    /// The decision for `element` itself: the last one, after the
    /// decisions for the steps in it, and the only one for that element.
    fn own_decision<'a>(decisions: &'a [MappingDecision], element: &str) -> &'a MappingDecision {
        let last = decisions.last().expect("a decision");
        assert_eq!(last.mule_element, element, "{decisions:?}");
        assert_eq!(
            decisions
                .iter()
                .filter(|d| d.mule_element == element)
                .count(),
            1,
            "{decisions:?}"
        );
        last
    }

    /// A foreach over the payload (no `collection`, or `#[payload]`) or
    /// over a variable is a split of the body or of the exchange property.
    /// That iterates the same elements only if the value is a Java
    /// collection, which the migrator does not know: never `DONE`.
    #[test]
    fn foreach_over_the_payload_or_a_variable_is_a_split_to_review() {
        const BODY: &str = "assuming the body is a Java collection";
        const PROPERTY: &str = "assuming the exchange property items holds a Java collection";
        for (attrs, expected, assumed) in [
            (vec![], "${body}", BODY),
            (vec![("collection", "#[payload]")], "${body}", BODY),
            (
                vec![("collection", "#[vars.items]")],
                "${exchangeProperty.items}",
                PROPERTY,
            ),
            (
                vec![("collection", "#[payload]"), ("batchSize", "1")],
                "${body}",
                BODY,
            ),
        ] {
            for rules in shipped_and_builtin_rules() {
                let (steps, decisions) =
                    steps_and_decisions(&foreach(&attrs, vec![logger("item")]), &rules);
                let (expression, stop_on_exception, steps, source) = only_split(steps);
                assert_eq!(expression, simple(expected), "{attrs:?}");
                assert!(stop_on_exception, "a foreach stops at the first failure");
                assert_eq!(steps.len(), 1, "{steps:?}");
                assert_eq!(source.element, "foreach");
                assert_eq!(source.attribute, "collection");
                assert_eq!(
                    source.original.as_deref(),
                    attrs
                        .iter()
                        .find(|(name, _)| *name == "collection")
                        .map(|(_, value)| *value)
                );
                assert_eq!(source.review.len(), 1, "{:?}", source.review);
                assert!(source.review[0].contains(assumed), "{:?}", source.review);

                let decision = own_decision(&decisions, "foreach");
                assert_eq!(decision.status, DecisionStatus::ManualReview);
                assert!(
                    decision.rationale.starts_with("foreach -> split; review: ")
                        && decision.rationale.contains(assumed),
                    "{}",
                    decision.rationale
                );
            }
        }
    }

    #[test]
    fn foreach_with_an_unconvertible_collection_is_flagged_and_keeps_its_steps() {
        for collection in [
            "#[payload.items]",
            "#[payload.lines()]",
            "#[1 to 3]",
            "payload",
        ] {
            for rules in shipped_and_builtin_rules() {
                let (steps, decisions) = steps_and_decisions(
                    &foreach(
                        &[("collection", collection)],
                        vec![logger("item"), logger("again")],
                    ),
                    &rules,
                );
                let (expression, _, steps, source) = only_split(steps);
                assert!(is_unconverted(&expression, collection), "{expression:?}");
                assert_eq!(steps.len(), 2, "{steps:?}");
                assert_eq!(source.original.as_deref(), Some(collection));
                assert!(source.review.is_empty(), "{:?}", source.review);

                let decision = own_decision(&decisions, "foreach");
                assert_eq!(decision.status, DecisionStatus::ManualReview);
                assert!(
                    decision
                        .rationale
                        .contains(&format!("the collection {collection} is not converted"))
                        && decision.rationale.contains("The route fails at this step"),
                    "{}",
                    decision.rationale
                );
            }
        }
    }

    /// With a `batchSize` the steps get lists of elements. A split hands
    /// over one element at a time: not converted, whatever the collection.
    #[test]
    fn foreach_with_a_batch_size_is_not_converted() {
        for (attrs, original) in [
            (
                vec![("batchSize", "2")],
                "payload (the default) with batchSize=\"2\"",
            ),
            (
                vec![
                    ("collection", "#[vars.items]"),
                    ("batchSize", "${batch.size}"),
                ],
                "#[vars.items] with batchSize=\"${batch.size}\"",
            ),
        ] {
            let (steps, decisions) =
                steps_and_decisions(&foreach(&attrs, vec![logger("batch")]), &[]);
            let (expression, _, steps, _) = only_split(steps);
            match &expression {
                Expression::Unconverted {
                    original: kept,
                    reason,
                } => {
                    assert_eq!(kept, original);
                    assert!(reason.contains("batchSize"), "{reason}");
                }
                other => panic!("{attrs:?} must not be converted, got {other:?}"),
            }
            assert_eq!(steps.len(), 1);
            let decision = own_decision(&decisions, "foreach");
            assert_eq!(decision.status, DecisionStatus::ManualReview);
            assert!(
                decision.rationale.contains("batchSize"),
                "{}",
                decision.rationale
            );
        }

        // The collection is not converted anyway: the batch size is one
        // more thing to know about.
        let (steps, _) = steps_and_decisions(
            &foreach(
                &[("collection", "#[payload.items]"), ("batchSize", "5")],
                vec![logger("batch")],
            ),
            &[],
        );
        let (expression, _, _, source) = only_split(steps);
        assert!(
            is_unconverted(&expression, "#[payload.items]"),
            "{expression:?}"
        );
        assert_eq!(source.review.len(), 1, "{:?}", source.review);
        assert!(
            source.review[0].contains("batchSize=\"5\""),
            "{:?}",
            source.review
        );
    }

    /// What Camel's split does not do as Mule's foreach does, if the steps
    /// in the foreach depend on it: a variable set in it is gone after each
    /// element, and there is no `counter` and no `rootMessage`.
    #[test]
    fn foreach_says_what_its_steps_rely_on_that_a_split_does_not_do() {
        let notes = |foreach: MuleElement| -> Vec<String> {
            let (steps, decisions) = steps_and_decisions(&foreach, &[]);
            let (_, _, _, source) = only_split(steps);
            let decision = own_decision(&decisions, "foreach");
            assert_eq!(decision.status, DecisionStatus::ManualReview);
            for note in &source.review {
                assert!(
                    decision.rationale.contains(note.as_str()),
                    "{note} is not in {}",
                    decision.rationale
                );
            }
            // The first note is the assumption about the collection.
            source.review[1..].to_vec()
        };

        assert_eq!(
            notes(foreach(&[], vec![logger("item #[payload]")])),
            Vec::<String>::new()
        );

        let sets = notes(foreach(
            &[],
            vec![set_variable("seen", "yes"), logger("item")],
        ));
        assert_eq!(sets.len(), 1, "{sets:?}");
        assert!(
            sets[0].starts_with("the steps set the variable seen: "),
            "{sets:?}"
        );

        let mut branch = elem("", "when", &[("expression", "#[vars.kind == 'a']")]);
        branch.children = vec![
            set_variable("total", "#[vars.total]"),
            set_variable("seen", "yes"),
            elem("", "remove-variable", &[("variableName", "kind")]),
            elem("http", "request", &[("target", "reply")]),
            set_variable("seen", "again"),
        ];
        let nested = notes(foreach(&[], vec![choice(vec![branch])]));
        assert_eq!(nested.len(), 1, "{nested:?}");
        assert!(
            nested[0].starts_with("the steps set the variables total, seen, kind, reply: "),
            "{nested:?}"
        );

        let counts = notes(foreach(
            &[],
            vec![logger(
                "item #[vars.counter] of #[vars.rootMessage.payload]",
            )],
        ));
        assert_eq!(counts.len(), 2, "{counts:?}");
        assert!(
            counts[0].starts_with("the steps read vars.counter"),
            "{counts:?}"
        );
        assert!(
            counts[1].starts_with("the steps read vars.rootMessage"),
            "{counts:?}"
        );

        // Renamed: the default names are ordinary variables then.
        let renamed = notes(foreach(
            &[
                ("counterVariableName", "i"),
                ("rootMessageVariableName", "root"),
            ],
            vec![
                logger("#[vars.counter] #[vars.rootMessage] counter i"),
                logger("#[vars['i']]"),
            ],
        ));
        assert_eq!(renamed.len(), 1, "{renamed:?}");
        assert!(
            renamed[0].starts_with("the steps read vars.i"),
            "{renamed:?}"
        );

        let calls = notes(foreach(
            &[],
            vec![
                elem("", "flow-ref", &[("name", "perItem")]),
                elem("", "flow-ref", &[("name", "audit")]),
            ],
        ));
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(
            calls[0].starts_with("the steps call perItem, audit (flow-ref)"),
            "{calls:?}"
        );
    }

    /// A scatter-gather sends the message to each of its routes; it does
    /// not iterate anything. It used to be emitted as a split of
    /// `simple("#[payload]")`.
    #[test]
    fn scatter_gather_is_not_emitted_as_a_split_and_fails_loudly() {
        let mut route = elem("", "route", &[]);
        route.children = vec![logger("one")];
        let mut scatter = elem("", "scatter-gather", &[]);
        scatter.children = vec![route];
        for rules in shipped_and_builtin_rules() {
            let (steps, decisions) = steps_and_decisions(&scatter, &rules);
            assert!(
                matches!(
                    &steps[..],
                    [RouteStep::RawDsl(todo), RouteStep::ThrowException { class, message }, ..]
                        if todo.starts_with("TODO: review this scatter-gather, it is not migrated")
                            && class == "UnsupportedOperationException"
                            && message == "scatter-gather not migrated"
                ),
                "{steps:?}"
            );
            assert!(
                !steps
                    .iter()
                    .any(|step| matches!(step, RouteStep::Split { .. })),
                "{steps:?}"
            );
            let own: Vec<_> = decisions
                .iter()
                .filter(|d| d.mule_element == "scatter-gather")
                .collect();
            assert_eq!(own.len(), 1, "{decisions:?}");
            assert_eq!(own[0].status, DecisionStatus::ManualReview);
            assert!(
                own[0].rationale.contains("The route fails at this step"),
                "{}",
                own[0].rationale
            );
        }
    }

    /// `<split expression="...">`: the expression is converted as the
    /// collection of a foreach is, never passed on as written.
    #[test]
    fn split_expression_is_converted_like_a_collection() {
        for (attrs, converted) in [
            (vec![("expression", "#[payload]")], Some("${body}")),
            (
                vec![("expression", "#[vars.lines]")],
                Some("${exchangeProperty.lines}"),
            ),
            (vec![("expression", "#[payload.items]")], None),
            (vec![], None),
        ] {
            let mut split = elem("", "split", &attrs);
            split.children = vec![logger("part")];
            let (steps, decisions) = steps_and_decisions(&split, &[]);
            let (expression, stop_on_exception, steps, source) = only_split(steps);
            match converted {
                Some(expected) => assert_eq!(expression, simple(expected)),
                None => assert!(
                    matches!(expression, Expression::Unconverted { .. }),
                    "{expression:?}"
                ),
            }
            assert!(!stop_on_exception);
            assert_eq!(steps.len(), 1);
            assert_eq!(source.element, "split");
            assert_eq!(source.attribute, "expression");
            assert_eq!(
                own_decision(&decisions, "split").status,
                DecisionStatus::ManualReview
            );
        }
    }

    // ── scheduler ───────────────────────────────────────────────────────

    /// `<scheduler>` with `strategy` in its `<scheduling-strategy>`, as
    /// Mule 4 writes a scheduler.
    fn scheduler(attrs: &[(&str, &str)], strategy: Vec<MuleElement>) -> MuleElement {
        let mut scheduling_strategy = elem("", "scheduling-strategy", &[]);
        scheduling_strategy.children = strategy;
        let mut scheduler = elem("", "scheduler", attrs);
        scheduler.children = vec![scheduling_strategy];
        scheduler
    }

    fn fixed_frequency(attrs: &[(&str, &str)]) -> MuleElement {
        scheduler(&[], vec![elem("", "fixed-frequency", attrs)])
    }

    fn cron(attrs: &[(&str, &str)]) -> MuleElement {
        scheduler(&[], vec![elem("", "cron", attrs)])
    }

    /// An application with one flow per `(name, source)`, the source in
    /// front of a logger, mapped with `rules`.
    async fn map_scheduled(
        flows: Vec<(&str, MuleElement)>,
        rules: &[Rule],
    ) -> (CamelProject, Vec<MappingDecision>) {
        let project = MuleProject {
            name: "jobs".into(),
            flows: flows
                .into_iter()
                .map(|(name, source)| flow(name, false, vec![source, logger("tick")]))
                .collect(),
            configs: vec![],
            properties: Default::default(),
            globals: vec![],
        };
        map_project(&project, rules, None).await.unwrap()
    }

    /// For a flow `nightlyFlow` with `source`: the source of its route, the
    /// decision about the scheduler and the artifact ids of the
    /// dependencies of the project.
    async fn map_scheduler_flow(
        source: MuleElement,
        rules: &[Rule],
    ) -> (RouteEndpoint, MappingDecision, Vec<String>) {
        let (camel, decisions) = map_scheduled(vec![("nightlyFlow", source)], rules).await;
        let about: Vec<&MappingDecision> = decisions
            .iter()
            .filter(|d| d.mule_element == "scheduler")
            .collect();
        assert_eq!(about.len(), 1, "{decisions:?}");
        (
            camel.routes[0].source.clone(),
            about[0].clone(),
            camel
                .maven_dependencies
                .iter()
                .map(|d| d.artifact_id.clone())
                .collect(),
        )
    }

    /// The schedule of a Mule 4 scheduler is in the element in its
    /// `<scheduling-strategy>`, not in attributes of `<scheduler>`. A fixed
    /// frequency is a Camel timer with the same period and the same start
    /// delay, both in milliseconds whatever the `timeUnit` is. The delay is
    /// always written: without `startDelay` Mule waits 0, Camel's timer
    /// 1000 ms. `frequency` (1000) and `timeUnit` (MILLISECONDS) have
    /// documented defaults too.
    #[tokio::test]
    async fn scheduler_with_a_fixed_frequency_is_a_timer_with_its_period_and_start_delay() {
        let rules = shipped_rules();
        for (attrs, uri) in [
            (
                vec![
                    ("frequency", "5000"),
                    ("startDelay", "1000"),
                    ("timeUnit", "MILLISECONDS"),
                ],
                "timer:nightlyFlow?period=5000&delay=1000",
            ),
            (
                vec![("frequency", "5000")],
                "timer:nightlyFlow?period=5000&delay=0",
            ),
            (
                vec![("frequency", "15"), ("timeUnit", "SECONDS")],
                "timer:nightlyFlow?period=15000&delay=0",
            ),
            (
                vec![
                    ("frequency", "10"),
                    ("timeUnit", "SECONDS"),
                    ("startDelay", "10"),
                ],
                "timer:nightlyFlow?period=10000&delay=10000",
            ),
            (
                vec![
                    ("frequency", "2"),
                    ("startDelay", "1"),
                    ("timeUnit", "MINUTES"),
                ],
                "timer:nightlyFlow?period=120000&delay=60000",
            ),
            (
                vec![("frequency", "1"), ("timeUnit", "HOURS")],
                "timer:nightlyFlow?period=3600000&delay=0",
            ),
            (
                vec![
                    ("frequency", "1"),
                    ("startDelay", "2"),
                    ("timeUnit", "DAYS"),
                ],
                "timer:nightlyFlow?period=86400000&delay=172800000",
            ),
            // The documented defaults: 1000, in the time unit.
            (vec![], "timer:nightlyFlow?period=1000&delay=0"),
            (
                vec![("timeUnit", "SECONDS")],
                "timer:nightlyFlow?period=1000000&delay=0",
            ),
        ] {
            let (source, decision, deps) =
                map_scheduler_flow(fixed_frequency(&attrs), &rules).await;
            assert_eq!(source.uri(), uri, "{attrs:?}");
            assert!(
                !matches!(source, RouteEndpoint::Unmigrated { .. }),
                "{attrs:?}: {source:?}"
            );
            assert_eq!(decision.rule_id.as_deref(), Some("scheduler-fixed"));
            assert!(deps.iter().any(|d| d == "camel-quarkus-timer"), "{deps:?}");
            assert!(
                !deps.iter().any(|d| d == "camel-quarkus-quartz"),
                "{deps:?}"
            );
        }
    }

    /// A cron strategy is a Camel quartz endpoint: Mule's scheduler takes
    /// Quartz cron expressions, and so does the endpoint, with `+` for the
    /// spaces between the fields. The time zone goes on the trigger; an
    /// expression without one names none.
    #[tokio::test]
    async fn scheduler_with_a_cron_expression_is_a_quartz_endpoint_with_its_time_zone() {
        let rules = shipped_rules();
        for (attrs, uri, names_a_time_zone) in [
            (
                vec![
                    ("expression", "0 0/5 * * * ?"),
                    ("timeZone", "Europe/Istanbul"),
                ],
                "quartz:nightlyFlow?cron=0+0/5+*+*+*+?&trigger.timeZone=Europe/Istanbul",
                true,
            ),
            (
                vec![
                    ("expression", "0 15 10 ? * MON-FRI 2027"),
                    ("timeZone", "America/Argentina/Buenos_Aires"),
                ],
                "quartz:nightlyFlow?cron=0+15+10+?+*+MON-FRI+2027\
                 &trigger.timeZone=America/Argentina/Buenos_Aires",
                true,
            ),
            // As the example in Mule's documentation writes it, with a
            // space behind the last field.
            (
                vec![("expression", "0/15 * * * * ? ")],
                "quartz:nightlyFlow?cron=0/15+*+*+*+*+?",
                false,
            ),
            (
                vec![("expression", "1 1 1 1,7 * ?")],
                "quartz:nightlyFlow?cron=1+1+1+1,7+*+?",
                false,
            ),
        ] {
            let (source, decision, deps) = map_scheduler_flow(cron(&attrs), &rules).await;
            assert_eq!(source.uri(), uri, "{attrs:?}");
            assert!(
                !matches!(source, RouteEndpoint::Unmigrated { .. }),
                "{attrs:?}: {source:?}"
            );
            assert_eq!(decision.rule_id.as_deref(), Some("scheduler-cron"));
            assert!(deps.iter().any(|d| d == "camel-quarkus-quartz"), "{deps:?}");
            assert!(!deps.iter().any(|d| d == "camel-quarkus-timer"), "{deps:?}");
            // Without a time zone the expression is read in the time zone
            // of the machine: that has to be checked, and the report says so.
            assert_eq!(
                !decision.rationale.contains("the cron has no timeZone"),
                names_a_time_zone,
                "{}",
                decision.rationale
            );
        }
    }

    /// A scheduler is never reported as done. What happens when a run is
    /// still in progress at the next tick is not known to be the same
    /// (Mule starts the next run all the same, or skips it with
    /// `disallowConcurrentExecution`, which is not carried over), and every
    /// instance of the application runs the schedule, where a Mule cluster
    /// runs it on one node. The conversion says what it assumes.
    #[tokio::test]
    async fn scheduler_is_converted_on_assumptions_that_the_report_names() {
        let rules = shipped_rules();
        for (source, endpoint, concurrency) in [
            (
                fixed_frequency(&[("frequency", "5000")]),
                "the Camel timer endpoint",
                "(here: not set)",
            ),
            (
                cron(&[
                    ("expression", "0 0 12 * * ?"),
                    ("timeZone", "America/Los_Angeles"),
                ]),
                "the Camel quartz endpoint",
                "(here: not set)",
            ),
            (
                scheduler(
                    &[("disallowConcurrentExecution", "true")],
                    vec![elem("", "fixed-frequency", &[("frequency", "10")])],
                ),
                "the Camel timer endpoint",
                "(here: \"true\")",
            ),
        ] {
            let (_, decision, _) = map_scheduler_flow(source, &rules).await;
            assert_eq!(decision.status, DecisionStatus::ManualReview);
            for assumption in [
                "converted assuming a run of the flow has ended when the next one is due",
                endpoint,
                concurrency,
                "disallowConcurrentExecution is not carried over",
                "every instance of this application runs the schedule",
            ] {
                assert!(
                    decision.rationale.contains(assumption),
                    "no {assumption:?} in: {}",
                    decision.rationale
                );
            }
        }

        // An attribute that is not read is named. What Studio adds
        // (doc:name, doc:id) is not one.
        let (source, decision, _) = map_scheduler_flow(
            scheduler(
                &[("doc:name", "Scheduler"), ("someOption", "x")],
                vec![elem(
                    "",
                    "fixed-frequency",
                    &[("frequency", "10"), ("jitter", "3"), ("doc:id", "0a1b")],
                )],
            ),
            &rules,
        )
        .await;
        assert_eq!(source.uri(), "timer:nightlyFlow?period=10&delay=0");
        assert_eq!(decision.status, DecisionStatus::ManualReview);
        assert!(
            decision
                .rationale
                .contains("not carried over: someOption of scheduler, jitter of fixed-frequency"),
            "{}",
            decision.rationale
        );
        assert!(
            !decision.rationale.contains("doc:"),
            "{}",
            decision.rationale
        );
    }

    /// The scheduler of flow `nightlyFlow` is not migrated, for the reason
    /// `why`: the route consumes from the idle `direct:` endpoint of a
    /// source that is not migrated, the report says why, and no timer or
    /// quartz endpoint, and no dependency for one, is in the project.
    async fn assert_scheduler_is_not_migrated(source: MuleElement, rules: &[Rule], why: &str) {
        let (source, decision, deps) = map_scheduler_flow(source, rules).await;
        assert!(
            matches!(&source, RouteEndpoint::Unmigrated { element, notes, .. }
                if element == "scheduler" && notes.iter().any(|note| note.contains(why))),
            "{why}: {source:?}"
        );
        assert_eq!(source.uri(), "direct:scheduler-nightlyFlow");
        assert_eq!(decision.status, DecisionStatus::ManualReview);
        let rationale = &decision.rationale;
        assert!(
            rationale.starts_with("scheduler is not migrated: "),
            "{rationale}"
        );
        assert!(rationale.contains(why), "{why}: {rationale}");
        assert!(
            rationale.contains("consumes from a direct: endpoint that nothing sends to"),
            "{rationale}"
        );
        assert!(
            !deps
                .iter()
                .any(|d| d == "camel-quarkus-timer" || d == "camel-quarkus-quartz"),
            "{why}: {deps:?}"
        );
    }

    /// A scheduler without exactly one `<scheduling-strategy>` with exactly
    /// one `<fixed-frequency>` or `<cron>` in it has no schedule that is
    /// read, and none is made up for it: not the 60000 ms the built-in
    /// mapping used to take, and not the defaults of a strategy that is not
    /// there.
    #[tokio::test]
    async fn scheduler_without_exactly_one_strategy_gets_no_made_up_schedule() {
        let rules = shipped_rules();
        let frequency = || elem("", "fixed-frequency", &[("frequency", "5000")]);
        let mut two_strategies = scheduler(&[], vec![frequency()]);
        two_strategies
            .children
            .push(two_strategies.children[0].clone());
        for (source, why) in [
            (
                elem("", "scheduler", &[]),
                "the element has no scheduling-strategy:",
            ),
            (
                two_strategies,
                "the element has more in it than one scheduling-strategy \
                 (scheduling-strategy, scheduling-strategy):",
            ),
            (scheduler(&[], vec![]), "its scheduling-strategy is empty:"),
            (
                scheduler(
                    &[],
                    vec![
                        frequency(),
                        elem("", "cron", &[("expression", "0 0 12 * * ?")]),
                    ],
                ),
                "its scheduling-strategy has more than one element in it \
                 (fixed-frequency, cron):",
            ),
            (
                scheduler(&[], vec![frequency(), frequency()]),
                "its scheduling-strategy has more than one element in it \
                 (fixed-frequency, fixed-frequency):",
            ),
            (
                scheduler(
                    &[],
                    vec![elem("acme", "calendar", &[("frequency", "5000")])],
                ),
                "its scheduling-strategy is a acme:calendar, and only a fixed-frequency or a \
                 cron is read:",
            ),
        ] {
            assert_scheduler_is_not_migrated(source, &rules, why).await;
        }

        // Without the rule that names the endpoint there is no endpoint.
        assert_scheduler_is_not_migrated(
            fixed_frequency(&[("frequency", "5000")]),
            &[],
            "no mapping rule with a camel_uri is loaded for fixed-frequency",
        )
        .await;
    }

    /// A value the schedule cannot be read from is not replaced by a
    /// default, and not passed on as it is: an expression, a property
    /// placeholder that no properties file of the project resolves, a
    /// frequency that is not a whole number greater than 0, a time unit or
    /// a character that is not known.
    #[tokio::test]
    async fn scheduler_with_a_value_that_cannot_be_read_is_not_migrated() {
        let rules = shipped_rules();
        let not_literal = "is an expression or has a property placeholder that is not resolved";
        let not_a_frequency = "of its fixed-frequency is not a whole number greater than 0";
        for (attrs, why) in [
            (
                vec![("frequency", "#[vars.frequency]")],
                format!("frequency=\"#[vars.frequency]\" of its fixed-frequency {not_literal}"),
            ),
            (
                vec![("frequency", "${poll.frequency}")],
                format!("frequency=\"${{poll.frequency}}\" of its fixed-frequency {not_literal}"),
            ),
            (
                vec![("frequency", "0")],
                format!("frequency=\"0\" {not_a_frequency}"),
            ),
            (
                vec![("frequency", "-5")],
                format!("frequency=\"-5\" {not_a_frequency}"),
            ),
            (
                vec![("frequency", "1.5")],
                format!("frequency=\"1.5\" {not_a_frequency}"),
            ),
            (
                vec![("frequency", "")],
                format!("frequency=\"\" {not_a_frequency}"),
            ),
            (
                vec![("frequency", "5000"), ("startDelay", "-1")],
                "startDelay=\"-1\" of its fixed-frequency is not a whole number of 0 or more"
                    .to_string(),
            ),
            (
                vec![("frequency", "5000"), ("startDelay", "${start.delay}")],
                format!("startDelay=\"${{start.delay}}\" of its fixed-frequency {not_literal}"),
            ),
            (
                vec![("frequency", "2"), ("timeUnit", "FORTNIGHTS")],
                "timeUnit=\"FORTNIGHTS\" of its fixed-frequency is not MILLISECONDS, SECONDS, \
                 MINUTES, HOURS or DAYS"
                    .to_string(),
            ),
            (
                vec![("frequency", "2"), ("timeUnit", "${poll.unit}")],
                format!("timeUnit=\"${{poll.unit}}\" of its fixed-frequency {not_literal}"),
            ),
            (
                vec![("frequency", "9223372036854775807"), ("timeUnit", "DAYS")],
                "frequency=\"9223372036854775807\" of its fixed-frequency is too large in \
                 milliseconds"
                    .to_string(),
            ),
        ] {
            assert_scheduler_is_not_migrated(fixed_frequency(&attrs), &rules, &why).await;
        }

        let not_written = "how to write it in an endpoint URI is not established";
        for (attrs, why) in [
            (vec![], "its cron has no expression:".to_string()),
            (
                vec![("expression", "  ")],
                "its cron has no expression:".to_string(),
            ),
            (
                vec![("expression", "${cron.nightly}")],
                format!("expression=\"${{cron.nightly}}\" of its cron {not_literal}"),
            ),
            (
                vec![("expression", "#[vars.cron]")],
                format!("expression=\"#[vars.cron]\" of its cron {not_literal}"),
            ),
            (
                vec![("expression", "0 15 10 ? * 6#3")],
                format!(
                    "expression=\"0 15 10 ? * 6#3\" of its cron has a character (#) other than \
                     letters, digits, spaces and * ? , / -: {not_written}"
                ),
            ),
            (
                vec![("expression", "0 0 12 * * ?"), ("timeZone", "GMT+3")],
                format!(
                    "timeZone=\"GMT+3\" of its cron is empty or has a character other than \
                     letters, digits and / _ -: {not_written}"
                ),
            ),
            (
                vec![("expression", "0 0 12 * * ?"), ("timeZone", "")],
                "timeZone=\"\" of its cron is empty or has a character other than".to_string(),
            ),
            (
                vec![("expression", "0 0 12 * * ?"), ("timeZone", "${job.zone}")],
                format!("timeZone=\"${{job.zone}}\" of its cron {not_literal}"),
            ),
        ] {
            assert_scheduler_is_not_migrated(cron(&attrs), &rules, &why).await;
        }
    }

    /// Every flow has a timer, or a trigger, of its own, named after the
    /// flow: the timer endpoints with one name share one timer and its
    /// thread, and the name of a Quartz trigger has to be unique. Names
    /// that are the same once they are made safe for a URI get a number.
    #[tokio::test]
    async fn every_scheduler_flow_has_a_timer_or_a_trigger_of_its_own() {
        let every_five_seconds = || fixed_frequency(&[("frequency", "5000")]);
        let at_noon = || cron(&[("expression", "0 0 12 * * ?"), ("timeZone", "UTC")]);
        let (camel, _) = map_scheduled(
            vec![
                ("ordersFlow", every_five_seconds()),
                ("pricesFlow", every_five_seconds()),
                ("sync orders", at_noon()),
                ("sync-orders", at_noon()),
                ("sync:orders", every_five_seconds()),
            ],
            &shipped_rules(),
        )
        .await;
        let consumed: Vec<String> = camel.routes.iter().map(|r| r.source.uri()).collect();
        assert_eq!(
            consumed,
            [
                "timer:ordersFlow?period=5000&delay=0",
                "timer:pricesFlow?period=5000&delay=0",
                "quartz:sync-orders?cron=0+0+12+*+*+?&trigger.timeZone=UTC",
                "quartz:sync-orders-2?cron=0+0+12+*+*+?&trigger.timeZone=UTC",
                "timer:sync-orders-3?period=5000&delay=0",
            ]
        );
    }
}
