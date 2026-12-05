//! How the chat names and draws each kind of agent a draft talks to, and
//! the words its model control uses for the agent's model and thinking
//! setting.

use std::path::Path;

use draftmux_chat_ui::AgentInfo;
use draftmux_chat_ui::chat_model::ModelTerms;
use draftmux_storage::Backend;
use draftmux_ui::assets::{ANTIGRAVITY_ICON, CLAUDE_CODE_ICON, OMP_ICON, OPENCODE_ICON, PI_ICON};
use gpui::SharedString;

use crate::session::AgentKind;

/// The chat's names and icon for `backend`'s agent; pi's with none, as the
/// header shows when no draft is.
pub(crate) fn agent_info(backend: Option<&Backend>) -> AgentInfo {
    kind_info(backend.map_or(AgentKind::Pi, AgentKind::of))
}

/// The chat's names and icon for the agent `kind`.
pub(crate) fn kind_info(kind: AgentKind) -> AgentInfo {
    match kind {
        AgentKind::Pi => AgentInfo {
            short_name: "pi",
            title: "Pi",
            icon: PI_ICON,
            icon_size: 12.,
        },
        // The ring around omp's mark needs a little more room than pi's.
        AgentKind::Omp => AgentInfo {
            short_name: "omp",
            title: "omp",
            icon: OMP_ICON,
            icon_size: 14.,
        },
        // The starburst's thin rays need a little more room than the pi
        // mark's solid blocks to look the same size.
        AgentKind::Claude => AgentInfo {
            short_name: "Claude",
            title: "Claude Code",
            icon: CLAUDE_CODE_ICON,
            icon_size: 14.,
        },
        AgentKind::Agy => AgentInfo {
            short_name: "Antigravity",
            title: "Antigravity",
            icon: ANTIGRAVITY_ICON,
            icon_size: 13.,
        },
        AgentKind::Opencode => AgentInfo {
            short_name: "opencode",
            title: "OpenCode",
            icon: OPENCODE_ICON,
            icon_size: 12.,
        },
    }
}

/// The model control's words for `backend`'s agent. A pi draft's model
/// list is its profile's, named by `profile_name` from the profile folder;
/// an omp draft's is its omp profile's, named by the profile's name.
pub(crate) fn model_terms(
    backend: &Backend,
    profile_name: impl FnOnce(&Path) -> SharedString,
) -> ModelTerms {
    match backend {
        Backend::Pi(pi) => ModelTerms {
            prefix: "π",
            unset: "no model",
            prefix_model: true,
            // pi names models by provider.
            provider_tooltip: true,
            unset_tooltip: None,
            picker_scope: profile_name(&pi.agent_dir),
            thinking_needs_model: true,
            thinking_heading: "Thinking",
            thinking_noun: "Thinking level",
            no_thinking: "The model doesn’t think.",
            auto_tooltip: None,
            per_prompt_tooltip: None,
            // pi lists only `off` for a model that doesn't think.
            min_levels: 2,
        },
        // omp names models as pi does, and also lists `auto`, which it
        // resolves for each prompt.
        Backend::Omp(omp) => ModelTerms {
            prefix: "omp",
            unset: "no model",
            prefix_model: true,
            provider_tooltip: true,
            unset_tooltip: None,
            picker_scope: crate::profiles::omp_profile_name(omp.profile.as_deref()).into(),
            thinking_needs_model: true,
            thinking_heading: "Thinking",
            thinking_noun: "Thinking level",
            no_thinking: "The model doesn’t think.",
            auto_tooltip: None,
            per_prompt_tooltip: Some("omp picks the thinking level for each prompt."),
            min_levels: 2,
        },
        Backend::Claude(_) => ModelTerms {
            prefix: "Claude",
            unset: "default model",
            prefix_model: true,
            provider_tooltip: false,
            unset_tooltip: Some("Continues on the session's own model"),
            picker_scope: "Claude Code".into(),
            thinking_needs_model: false,
            thinking_heading: "Effort",
            thinking_noun: "Effort",
            no_thinking: "The model has no effort setting.",
            auto_tooltip: Some("Claude Code picks the effort for the model."),
            per_prompt_tooltip: None,
            min_levels: 1,
        },
        // agy's model and thinking level are its session's configuration
        // options.
        Backend::Agy(_) => ModelTerms {
            prefix: "agy",
            unset: "default model",
            prefix_model: true,
            provider_tooltip: false,
            unset_tooltip: None,
            picker_scope: "Antigravity".into(),
            thinking_needs_model: false,
            thinking_heading: "Thinking",
            thinking_noun: "Thinking level",
            no_thinking: "The model has no thinking setting.",
            auto_tooltip: None,
            per_prompt_tooltip: None,
            min_levels: 1,
        },
        Backend::Opencode(_) => ModelTerms {
            prefix: "OpenCode",
            unset: "default model",
            // The tooltip names the provider.
            prefix_model: false,
            provider_tooltip: true,
            unset_tooltip: None,
            picker_scope: "OpenCode".into(),
            thinking_needs_model: true,
            thinking_heading: "Variant",
            thinking_noun: "Variant",
            no_thinking: "The model has no variants.",
            auto_tooltip: Some("The model's default variant."),
            per_prompt_tooltip: None,
            min_levels: 1,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use draftmux_agent::{Model, State};
    use draftmux_storage::{AgySession, ClaudeSession, OpencodeSession};
    use std::fmt::Write as _;

    fn state(model: Option<&str>, running: Option<&str>, thinking: Option<&str>) -> State {
        State {
            model: model.map(|id| Model {
                provider: "prov".into(),
                id: id.into(),
            }),
            thinking: thinking.map(Into::into),
            running: running.map(Into::into),
        }
    }

    /// Everything the chat shows for one agent, one line per state and
    /// thinking-level list. Only Claude reports a model a run used
    /// (`State::running`), so the other agents' states have none.
    /// `default_thinking` is the agent's capability.
    fn snapshot(backend: &Backend, default_thinking: bool, reports_running: bool) -> String {
        let info = agent_info(Some(backend));
        let terms = model_terms(backend, |_| "work".into());
        let mut out = String::new();
        writeln!(
            out,
            "header {:?} {:?} {} {}",
            info.title, info.short_name, info.icon, info.icon_size
        )
        .unwrap();
        writeln!(
            out,
            "picker {:?} heading {:?} error {:?}",
            terms.picker_scope,
            terms.thinking_heading,
            terms.thinking_error()
        )
        .unwrap();
        let states = [
            None,
            Some(state(None, None, None)),
            Some(state(None, Some("run-1"), Some("high"))),
            Some(state(Some("m-1"), None, None)),
            Some(state(Some("m-1"), Some("m-1"), Some("high"))),
            Some(state(Some("m-1"), Some("run-1"), Some("off"))),
        ];
        let states = states.map(|state| {
            state.map(|mut state| {
                if !reports_running {
                    state.running = None;
                }
                state
            })
        });
        let off = ["off".to_owned()];
        let two = ["off".to_owned(), "low".to_owned()];
        let lists: [Option<&[String]>; 4] = [None, Some(&[]), Some(&off), Some(&two)];
        for state in &states {
            let state = state.as_ref();
            writeln!(
                out,
                "{:?}: label {:?} tooltip {:?}",
                state.map(|s| (s.model.as_ref().map(|m| &m.id), &s.running, &s.thinking)),
                terms.label(state),
                terms.tooltip(state),
            )
            .unwrap();
            let Some(shown) = terms.thinking(state, default_thinking) else {
                writeln!(out, "  thinking hidden").unwrap();
                continue;
            };
            for levels in lists {
                writeln!(
                    out,
                    "  thinking {shown:?} levels {levels:?}: changeable {} tooltip {:?}",
                    terms.changeable(levels),
                    terms.thinking_tooltip(state, levels, &shown),
                )
                .unwrap();
            }
        }
        out
    }

    #[test]
    fn pinned_text() {
        let claude: ClaudeSession =
            serde_json::from_str(r#"{"session_id":"00000000-0000-0000-0000-000000000000"}"#)
                .unwrap();
        let opencode: OpencodeSession = serde_json::from_str(r#"{"session_id":"ses_1"}"#).unwrap();
        let out = [
            snapshot(&Backend::pi("/profiles/work"), false, false),
            snapshot(
                &Backend::omp("/home/.omp/profiles/work/agent", Some("work".into())),
                false,
                false,
            ),
            snapshot(&Backend::Claude(claude), true, true),
            snapshot(&Backend::Agy(AgySession::default()), false, false),
            snapshot(&Backend::Opencode(opencode), true, false),
        ]
        .join("\n");
        let pinned = include_str!("agent_info_pinned.txt");
        if out != pinned {
            println!("<<<{out}>>>");
        }
        assert!(out == pinned, "the chat's agent text changed");
    }

    /// With no draft, the header shows pi.
    #[test]
    fn no_draft_shows_pi() {
        assert_eq!(agent_info(None), agent_info(Some(&Backend::pi("/p"))));
    }

    /// omp's `auto` level is its own, picked for each prompt, and its
    /// picker names the omp profile.
    #[test]
    fn omp_names_its_per_prompt_level_and_profile() {
        let terms = model_terms(&Backend::omp("/home/.omp/agent", None), |_| {
            unreachable!("omp profiles are named by omp")
        });
        assert_eq!(terms.picker_scope, "default");
        let auto = state(Some("m-1"), None, Some("auto"));
        assert_eq!(
            terms.thinking_tooltip(Some(&auto), None, "auto"),
            "omp picks the thinking level for each prompt. Click to change it for this draft."
        );
        let high = state(Some("m-1"), None, Some("high"));
        assert_eq!(
            terms.thinking_tooltip(Some(&high), None, "high"),
            "Thinking level high. Click to change it for this draft."
        );
    }

    /// The model picker names a pi draft's profile.
    #[test]
    fn pi_picker_names_the_profile() {
        let terms = model_terms(&Backend::pi("/profiles/work"), |dir| {
            dir.display().to_string().into()
        });
        assert_eq!(terms.picker_scope, "/profiles/work");
    }
}
