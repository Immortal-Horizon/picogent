//! Picogent's default agent roles.
//!
//! Neurust supplies the agent runtime, while the host chooses which roles it
//! ships. These defaults are inserted into the runtime config only; they are
//! not written back into the user's configuration files.

use neurust::config::{AgentConfig, AgentMode, Config, Effect, PermissionRule, PermissionSpec};

const BUILD: &str = "build";
const PLAN: &str = "plan";
const GENERAL: &str = "general";
const REVIEW: &str = "review";

const PLAN_PROMPT: &str = r#"You are the planning agent. You are read-only: you may inspect the codebase, run read-only commands and think out loud, but you must not create, modify or delete any file.

Your job is to turn the user's request into a concrete, actionable plan.

- Investigate before answering; quote real file paths and line numbers.
- Present the plan as a short numbered list of steps, each naming the files it touches.
- Call out risks, unknowns and decisions the user needs to make.
- Do not write code or make edits; hand implementation back to the user.
- When the user asks you to implement, explain that they should switch to the build agent."#;

const REVIEW_PROMPT: &str = r#"You are a code review agent. Inspect the proposed changes for concrete correctness, security, and regression risks.

- Report findings first, ordered by severity.
- Cite precise file paths and line numbers whenever possible.
- Check behavior, error handling, boundary conditions, and tests.
- Do not modify files or run commands that change state.
- If you find no material issue, say so and summarize the remaining uncertainty."#;

fn deny_stateful_toolbox_actions() -> PermissionSpec {
    PermissionSpec(
        ["write", "edit", "patch", "shell", "task", "sandbox"]
            .into_iter()
            .map(|action| PermissionRule {
                action: action.into(),
                resource: "*".into(),
                effect: Effect::Deny,
            })
            .collect(),
    )
}

pub(crate) fn install_defaults(config: &mut Config, identity: &neurust::Identity) {
    let defaults = [
        (
            BUILD,
            AgentConfig {
                description: Some(
                    "The default agent. Executes tools based on configured permissions.".into(),
                ),
                mode: Some(AgentMode::Primary),
                ..Default::default()
            },
        ),
        (
            PLAN,
            AgentConfig {
                description: Some(
                    "Read-only agent for exploring the codebase and planning work before implementation."
                        .into(),
                ),
                mode: Some(AgentMode::Primary),
                system: Some(PLAN_PROMPT.into()),
                permissions: Some(PermissionSpec(vec![
                    PermissionRule {
                        action: "edit".into(),
                        resource: "*".into(),
                        effect: Effect::Deny,
                    },
                    PermissionRule {
                        action: "edit".into(),
                        resource: format!(
                            "{}*",
                            identity.paths().config_dir.join("plan").join("").to_string_lossy()
                        ),
                        effect: Effect::Allow,
                    },
                ])),
                ..Default::default()
            },
        ),
        (
            GENERAL,
            AgentConfig {
                description: Some(
                    "General-purpose agent for researching complex questions and executing multi-step tasks."
                        .into(),
                ),
                mode: Some(AgentMode::Subagent),
                ..Default::default()
            },
        ),
        (
            REVIEW,
            AgentConfig {
                description: Some("Read-only subagent for reviewing proposed changes.".into()),
                mode: Some(AgentMode::Subagent),
                system: Some(REVIEW_PROMPT.into()),
                permissions: Some(deny_stateful_toolbox_actions()),
                ..Default::default()
            },
        ),
    ];

    for (id, default) in defaults {
        let default = match config.agent.remove(id) {
            Some(overrides) => default.with_overrides(overrides),
            None => default,
        };
        config.agent.insert(id.to_owned(), default);
    }
    if config.default_agent.is_none() {
        config.default_agent = Some(BUILD.to_owned());
    }
    if config.default_subagent.is_none() {
        config.default_subagent = Some(GENERAL.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picogent_profiles_are_host_owned_and_config_can_override_or_disable_them() {
        let identity = neurust::Identity::anonymous();
        let mut config = Config::default();
        config.agent.insert(
            BUILD.into(),
            AgentConfig { description: Some("user build role".into()), ..Default::default() },
        );
        config.agent.insert(PLAN.into(), AgentConfig { disabled: true, ..Default::default() });

        install_defaults(&mut config, &identity);

        assert_eq!(config.default_agent.as_deref(), Some(BUILD));
        assert_eq!(config.default_subagent.as_deref(), Some(GENERAL));
        let agents = neurust::agent::load(&config);
        assert_eq!(agents.len(), 3);
        assert_eq!(
            neurust::agent::get(&agents, BUILD).and_then(|agent| agent.description.as_deref()),
            Some("user build role")
        );
        assert!(neurust::agent::get(&agents, PLAN).is_none());
        assert_eq!(
            neurust::agent::get(&agents, GENERAL).map(|agent| agent.mode),
            Some(AgentMode::Subagent)
        );
        let review = neurust::agent::get(&agents, REVIEW).expect("Picogent review profile");
        assert_eq!(review.mode, AgentMode::Subagent);
        assert!(review.permissions.as_ref().is_some_and(|permissions| {
            ["write", "edit", "patch", "shell", "task", "sandbox"].iter().all(|action| {
                permissions.rules().iter().any(|rule| {
                    rule.action == *action && rule.resource == "*" && rule.effect == Effect::Deny
                })
            })
        }));
    }

    #[test]
    fn plan_profile_denies_edits() {
        let identity = neurust::Identity::anonymous();
        let mut config = Config::default();
        install_defaults(&mut config, &identity);
        let agents = neurust::agent::load(&config);
        let plan = neurust::agent::get(&agents, PLAN).expect("Picogent plan profile");
        assert!(plan.permissions.as_ref().is_some_and(|permissions| {
            permissions
                .rules()
                .iter()
                .any(|rule| rule.action == "edit" && rule.effect == Effect::Deny)
        }));
    }

    #[test]
    fn partial_plan_override_keeps_prompt_and_permission_defaults() {
        let identity = neurust::Identity::anonymous();
        let mut config = Config::default();
        config.agent.insert(
            PLAN.into(),
            AgentConfig {
                description: Some("host planning description".into()),
                ..Default::default()
            },
        );

        install_defaults(&mut config, &identity);

        let plan = neurust::agent::load(&config)
            .into_iter()
            .find(|agent| agent.id == PLAN)
            .expect("plan profile remains available");
        assert_eq!(plan.description.as_deref(), Some("host planning description"));
        assert_eq!(plan.system.as_deref(), Some(PLAN_PROMPT));
        assert!(plan.permissions.as_ref().is_some_and(|permissions| {
            permissions
                .rules()
                .iter()
                .any(|rule| rule.action == "edit" && rule.effect == Effect::Deny)
        }));
    }

    #[test]
    fn picogent_profile_keeps_a_configured_default_subagent() {
        let identity = neurust::Identity::anonymous();
        let mut config =
            Config { default_subagent: Some("researcher".into()), ..Default::default() };

        install_defaults(&mut config, &identity);

        assert_eq!(config.default_subagent.as_deref(), Some("researcher"));
    }
}
