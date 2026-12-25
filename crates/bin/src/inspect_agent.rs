//! Render only the authorized metadata in the core inspection report.

use chaz_core::{
    agent_folder::{AgentFolders, DraftStatus},
    config::Config,
    inspection::{
        Individual, Model, ReadFailure, Revision, SessionReport, Target, inspect_agents,
        resources::BankRefs,
    },
};
use std::fmt::Display;
use std::path::Path;

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Full DB ID of the primary Agent.
    #[arg(long, value_name = "ID")]
    agent_db: String,
    /// Full DB ID of a second Agent to compare against the primary.
    #[arg(long, value_name = "ID")]
    compare_agent_db: Option<String>,
    /// Full DB ID of an existing session or job for the primary Agent only.
    #[arg(long, value_name = "ID")]
    session_db: Option<String>,
}

pub(crate) async fn run(args: &Args, config: &Config) -> anyhow::Result<()> {
    let connected = crate::inspect_model::connect(config).await?;
    let folders = config
        .agent_config_dir
        .as_deref()
        .map(|path| chaz_core::agent::expand_home(Path::new(path)))
        .or_else(crate::default_agent_config_dir)
        .map(AgentFolders::new);
    let report = Box::pin(inspect_agents(
        &connected.user,
        config,
        folders.as_ref(),
        &args.agent_db,
        args.compare_agent_db.as_deref(),
        args.session_db.as_deref(),
    ))
    .await;

    println!("Primary Agent");
    individual(&report.primary);
    if let Some(other) = &report.comparison {
        println!("\nComparison Agent");
        individual(other);
        println!("\nDifferences (reported Agent metadata only)");
        match (&report.primary, other) {
            (Ok(primary), Ok(other)) => differences(primary, other),
            _ => println!("  Unavailable: both Agents must be readable."),
        }
    }
    println!("\nCoverage: bounded local reads, not a complete roster or a single snapshot.");
    println!("Prompt and skill bodies, model names, and personal skill counts are not reported.");
    println!("Actual tool and resource use: unknown.");
    if let Ok(primary) = &report.primary
        && let Some(Ok(session)) = &primary.session
        && session.assignment.is_some()
    {
        println!("{}", crate::inspect_model::JOBS_HINT);
        println!("Jobs has its own access checks; recorded, not proven live.");
    }
    anyhow::ensure!(report.primary.is_ok(), "Primary Agent inspection failed");
    Ok(())
}

fn failure(reason: ReadFailure) -> &'static str {
    match reason {
        ReadFailure::Denied => "Denied",
        ReadFailure::Stale => "Stale (record does not match the primary Agent)",
        ReadFailure::Unavailable => "Unavailable locally",
        ReadFailure::Invalid => "Invalid ID or metadata",
    }
}

// Only verified roots and revision digests reach this boundary. They are
// already printable ASCII; never substitute input selectors or record labels.
fn handle(value: impl Display) -> String {
    value.to_string().escape_default().to_string()
}

fn revision(value: &Revision, selected: &str) {
    println!("    Role DB: {}", handle(&value.role_id));
    println!("    {selected}: {}", handle(&value.selected));
    println!("    Current revision: {}", handle(&value.current));
    println!(
        "    Revision status: {}; Role: {}",
        if value.selected == value.current {
            "current"
        } else {
            "older than current"
        },
        if value.retired { "retired" } else { "active" },
    );
}

fn draft(status: DraftStatus) -> &'static str {
    match status {
        DraftStatus::Matches => "matches accepted projection",
        DraftStatus::Changed => "changed (not accepted)",
        DraftStatus::ProjectionPending => "projection pending",
        DraftStatus::Unknown => "unknown",
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn model(value: &Model) -> String {
    format!(
        "{} ({})",
        value.source.label(),
        if value.resolved {
            "resolved locally"
        } else {
            "unavailable locally"
        },
    )
}

fn count(value: Option<usize>, absent: &str) -> String {
    value.map_or_else(|| absent.to_owned(), |n| n.to_string())
}

fn ceiling(value: &chaz_core::inspection::Ceiling) -> String {
    let limit = |n| count(n, "unrestricted at this layer");
    format!(
        "shell allow={}, shell deny={}, network endpoints={}, private network={}, file read={}, file write={}",
        limit(value.shell),
        value.shell_denials,
        limit(value.network),
        value.private_network.map_or("unspecified", yes_no),
        limit(value.file_read),
        limit(value.file_write),
    )
}

fn banks(label: &str, value: BankRefs) {
    println!(
        "  {label} references: {} configured in covered data; verified direct grants: {} read-only, {} write; {} denied, {} unavailable, {} invalid{}",
        value.configured,
        value.verified_direct_read,
        value.verified_direct_write,
        value.denied,
        value.unavailable,
        value.invalid,
        if value.incomplete {
            " (incomplete)"
        } else {
            ""
        },
    );
}

fn individual(result: &Result<Individual, ReadFailure>) {
    let agent = match result {
        Ok(agent) => agent,
        Err(reason) => {
            println!("  Agent: {}", failure(*reason));
            return;
        }
    };
    println!("  Agent DB: {}", handle(&agent.agent_id));
    println!("  Settings: accepted Agent DB");
    match &agent.common {
        None => println!("  Common instructions: no Role binding"),
        Some(Err(reason)) => println!("  Common instructions: {}", failure(*reason)),
        Some(Ok(adoption)) => {
            println!("  Common instructions: adopted Role");
            revision(&adoption.role, "Adopted revision");
            println!("    Role routing opt-in: {}", yes_no(adoption.routing));
            match &adoption.local {
                Err(reason) => println!("    Locally visible members: {}", failure(*reason)),
                Ok(local) => {
                    println!(
                        "    Locally visible members: {} ({})",
                        local.members.len(),
                        if local.incomplete {
                            "incomplete; not routing order"
                        } else {
                            "not routing order"
                        },
                    );
                    for member in &local.members {
                        println!("      Member Agent DB: {}", handle(member));
                    }
                }
            }
        }
    }
    println!(
        "  Individual addendum: inline={}, file refs={}, source bundle={}",
        yes_no(agent.individual.inline),
        agent.individual.files,
        yes_no(agent.individual.bundled),
    );
    println!("  Managed draft: {}", draft(agent.draft));
    println!(
        "  Agent default model source: {}",
        model(&agent.default_model)
    );
    println!(
        "  Configured tools: {}; tool profile configured: {}; per-tool grants: {}",
        count(agent.configured_tools, "no explicit list"),
        yes_no(agent.profile_configured),
        agent.per_tool_grants,
    );
    println!("  Agent capability ceiling: {}", ceiling(&agent.ceiling));
    banks("Memory bank", agent.resources.memory_banks);
    banks("Skill bank", agent.resources.skill_banks);
    println!(
        "  Configured provider defaults: {} (not grants)",
        agent.resources.configured_provider_defaults,
    );
    match &agent.session {
        None => (),
        Some(Err(reason)) => println!("  Session: {}", failure(*reason)),
        Some(Ok(saved)) => session(saved),
    }
}

fn session(saved: &SessionReport) {
    println!("  Session DB: {}", handle(&saved.session_id));
    if let Some(settings) = &saved.settings {
        println!("    Session model source: {}", model(&settings.model));
        println!(
            "    Model route differs from Agent default: {}",
            settings.differs_from_default.map_or("unknown", yes_no),
        );
        println!(
            "    Local Agent key is a direct session writer: {}",
            settings.local_writer.map_or_else(failure, yes_no),
        );
        println!(
            "    Session capability ceiling: {}",
            ceiling(&settings.ceiling)
        );
    } else {
        println!("    Session settings: unavailable (no verified roster attachment)");
    }
    if let Some(job) = &saved.assignment {
        let target = match job.target {
            Target::Direct => "direct Agent",
            Target::Role => "Role-selected Agent",
        };
        println!("    Recorded target: {target}");
        match &job.pin {
            None => println!("    Job pin: no Role revision recorded"),
            Some(Err(reason)) => println!("    Job pin: {}", failure(*reason)),
            Some(Ok(pin)) => revision(pin, "Job-pinned revision"),
        }
        match &job.acceptance {
            None => println!("    Acceptance: no record found"),
            Some(accepted) => {
                println!(
                    "    Acceptance: matching record; tool ceiling: {}",
                    accepted.tools
                );
                println!(
                    "    Accepted capability ceiling: {}",
                    ceiling(&accepted.capabilities)
                );
            }
        }
    } else {
        println!("    Recorded assignment: not a job session");
    }
}

fn differences(a: &Individual, b: &Individual) {
    // Compare only the metadata exposed here. Equal counts or source labels
    // do not establish equality of prompts, model routes, grants, or tools.
    let differing = [
        (
            match (&a.common, &b.common) {
                (Some(Ok(a)), Some(Ok(b))) => {
                    a.role.role_id != b.role.role_id
                        || a.role.selected != b.role.selected
                        || a.routing != b.routing
                }
                (Some(Ok(_)), None) | (None, Some(Ok(_))) => true,
                _ => false,
            },
            "Role binding, adoption or routing opt-in",
        ),
        (
            (
                a.individual.inline,
                a.individual.files,
                a.individual.bundled,
            ) != (
                b.individual.inline,
                b.individual.files,
                b.individual.bundled,
            ),
            "individual addendum metadata",
        ),
        (
            (a.default_model.source, a.default_model.resolved)
                != (b.default_model.source, b.default_model.resolved),
            "default model source or local resolution status",
        ),
        (
            (
                a.configured_tools,
                a.profile_configured,
                a.per_tool_grants,
                &a.ceiling,
            ) != (
                b.configured_tools,
                b.profile_configured,
                b.per_tool_grants,
                &b.ceiling,
            ),
            "tool configuration or capability ceiling metadata",
        ),
        (
            a.resources != b.resources,
            "observed resource counts or coverage",
        ),
    ];
    let mut labels = differing
        .into_iter()
        .filter_map(|(differs, label)| differs.then_some(label))
        .peekable();
    if labels.peek().is_none() {
        println!(
            "  No differences established in the compared fields; equivalence is not established."
        );
    }
    for label in labels {
        println!("  - {label}");
    }
}
