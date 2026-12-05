//! The Agent pages' form: pop-ups, override markers and rows.

use super::*;

impl SettingsWindow {
    /// A pop-up for `field` with its menu or model picker when open.
    pub(super) fn popup(
        &self,
        field: Field,
        text: SharedString,
        inherited: bool,
        width: Option<f32>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let c = &Colors::get(cx);
        let id = SharedString::from(format!("popup-{field:?}"));
        let menu = self
            .menu
            .as_ref()
            .filter(|(open, _)| *open == field)
            .map(|(_, items)| {
                let this = cx.entity().downgrade();
                let dismiss = this.clone();
                menu_panel(
                    c,
                    items,
                    move |choice, window, cx| {
                        this.update(cx, |this, cx| this.choose(choice, window, cx))
                            .ok();
                    },
                    move |_, cx| {
                        dismiss
                            .update(cx, |this, cx| {
                                this.menu = None;
                                cx.notify();
                            })
                            .ok();
                    },
                )
                .popup()
            });
        let picker = self
            .picker
            .as_ref()
            .filter(|(open, ..)| Field::Model(*open) == field)
            .map(|(_, picker, _)| picker.clone());
        div()
            .relative()
            .child(popup_button(
                c,
                gpui::ElementId::Name(id),
                text,
                inherited,
                width,
                cx.listener(move |this, _, _, cx| this.open_menu(field, cx)),
            ))
            .when_some(menu, |button, menu| button.child(deferred(menu)))
            .when_some(picker, |button, picker| {
                button.child(deferred(
                    anchored()
                        .anchor(Anchor::TopLeft)
                        .offset(point(px(0.), px(24.)))
                        .child(picker),
                ))
            })
            .into_any_element()
    }

    /// A form row of a field that a rule can override: on a rule page, an
    /// overridden field gets a dot and a reset button, an inherited one the
    /// name of the scope it comes from.
    #[expect(clippy::too_many_arguments, reason = "one call per row kind")]
    pub(super) fn scoped_row(
        &self,
        field: Field,
        title: &'static str,
        notes: Vec<AnyElement>,
        set: bool,
        inherited_from: Option<Source>,
        control: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let c = &Colors::get(cx);
        let overridden = set && inherited_from.is_some();
        let marker = if overridden {
            Some(
                reset_button(
                    c,
                    gpui::ElementId::Name(format!("reset-{field:?}").into()),
                    cx.listener(move |this, _, _, cx| this.reset(field, cx)),
                )
                .into_any_element(),
            )
        } else {
            inherited_from
                .map(|source| source_tag(c, self.source_name(source, cx), false).into_any_element())
        };
        row(
            label(c, title, overridden),
            notes,
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .children(marker)
                .child(control),
        )
        .into_any_element()
    }

    pub(super) fn agent_form(
        &self,
        own: &Scope,
        resolved: &Resolved,
        inherited: Option<&Resolved>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let c = &Colors::get(cx);
        let is_rule = inherited.is_some();
        let target_row = self.scoped_row(
            Field::Target,
            "Target",
            vec![description(c, "For drafts handed off without --target")],
            own.target.is_some(),
            inherited.map(|i| i.target.source),
            self.popup(
                Field::Target,
                resolved.target.value.label().into(),
                own.target.is_none(),
                None,
                cx,
            ),
            cx,
        );
        let instructions = self.instructions_row(own, inherited, cx);
        let backend_row = self.scoped_row(
            Field::Backend,
            "Backend",
            vec![description(
                c,
                "Where sessions continue when handed off without --backend. pi moves Claude \
                 Code sessions to pi, omp moves pi and Claude Code sessions to omp; omp \
                 sessions always continue on omp. It also picks the agent of blank drafts",
            )],
            own.backend.is_some(),
            inherited.map(|i| i.backend.source),
            self.popup(
                Field::Backend,
                backend_label(resolved.backend.value),
                own.backend.is_none(),
                Some(150.),
                cx,
            ),
            cx,
        );
        let handoff_row = self.scoped_row(
            Field::Handoff,
            "Hand-off context",
            vec![description(
                c,
                "Summary starts the draft's agent fresh from a summary the handing-off agent \
                 writes, so replies come faster. It can still read the session for details",
            )],
            own.handoff.is_some(),
            inherited.map(|i| i.handoff.source),
            self.popup(
                Field::Handoff,
                handoff_label(resolved.handoff.value),
                own.handoff.is_none(),
                Some(150.),
                cx,
            ),
            cx,
        );
        let profile_row = self.scoped_row(
            Field::Profile,
            "Profile",
            vec![description(
                c,
                "For sessions not stored in a pi profile, such as Claude Code handoffs",
            )],
            own.profile.is_some(),
            inherited.map(|i| i.profile.source),
            self.popup(
                Field::Profile,
                self.profile_label(resolved.profile.value.as_deref(), cx),
                own.profile.is_none(),
                None,
                cx,
            ),
            cx,
        );
        let context_on = resolved.context_files.value;
        let context_row = self.scoped_row(
            Field::ContextFiles,
            "Context files",
            vec![description(
                c,
                "AGENTS.md and CLAUDE.md up the directory tree. Turning them off changes \
                 the system prompt, so the first reply isn't cached",
            )],
            own.context_files.is_some(),
            inherited.map(|i| i.context_files.source),
            switch(
                c,
                "context-files",
                context_on,
                own.context_files.is_none() && is_rule,
                cx.listener(move |this, _, _, cx| {
                    this.update_scope(|scope| scope.context_files = Some(!context_on), cx)
                }),
            ),
            cx,
        );
        let model_row = |agent, role, cx: &mut Context<Self>| {
            self.model_row(Slot { agent, role }, own, resolved, inherited, cx)
        };
        let drafting = model_row(Agent::Pi, Role::Drafting, cx);
        let selection = model_row(Agent::Pi, Role::Selection, cx);
        let claude_drafting = model_row(Agent::Claude, Role::Drafting, cx);
        let claude_selection = model_row(Agent::Claude, Role::Selection, cx);
        let omp_profile_row = self.scoped_row(
            Field::OmpProfile,
            "Profile",
            vec![description(
                c,
                "For drafts on omp that don't continue an omp session, which keeps its own",
            )],
            own.omp_profile.is_some(),
            inherited.map(|i| i.omp_profile.source),
            self.popup(
                Field::OmpProfile,
                self.omp_profile_label(resolved.omp_profile.value.as_deref(), cx),
                own.omp_profile.is_none(),
                None,
                cx,
            ),
            cx,
        );
        let omp_drafting = model_row(Agent::Omp, Role::Drafting, cx);
        let omp_selection = model_row(Agent::Omp, Role::Selection, cx);
        let opencode_drafting = model_row(Agent::Opencode, Role::Drafting, cx);
        let opencode_selection = model_row(Agent::Opencode, Role::Selection, cx);

        let mut form = vec![
            group_title(c, "General").into_any_element(),
            group(c, vec![target_row, instructions, backend_row, handoff_row]).into_any_element(),
            group_title(c, "pi").into_any_element(),
            group(c, vec![profile_row, drafting, selection, context_row]).into_any_element(),
        ];
        if !is_rule {
            form.push(
                note(
                    c,
                    "Drafts continue on the model their source session used, and selection \
                     actions reuse it, so the provider's prompt cache covers the forked \
                     conversation. The profile's settings.json default only applies when a \
                     session names no model, as with Claude Code sessions converted to pi.",
                )
                .into_any_element(),
            );
        }
        form.push(group_title(c, "omp").into_any_element());
        form.push(
            group(c, vec![omp_profile_row, omp_drafting, omp_selection]).into_any_element(),
        );
        form.push(group_title(c, "Claude Code").into_any_element());
        form.push(group(c, vec![claude_drafting, claude_selection]).into_any_element());
        form.push(group_title(c, "OpenCode").into_any_element());
        form.push(group(c, vec![opencode_drafting, opencode_selection]).into_any_element());
        form
    }

    fn instructions_row(
        &self,
        own: &Scope,
        inherited: Option<&Resolved>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let c = &Colors::get(cx);
        let rule = match self.page {
            Page::Rule(ix) => self.settings(cx).directories.get(ix).map(|rule| (ix, rule)),
            _ => None,
        };
        let replace = rule.is_some_and(|(_, rule)| rule.replace_instructions);
        let overridden = rule.is_some() && (own.instructions.is_some() || replace);
        let inherited_text = inherited.and_then(|i| {
            i.instructions
                .value
                .clone()
                .map(|text| (text, self.source_name(i.instructions.source, cx)))
        });
        let desc = match (&inherited_text, replace) {
            (None, _) => {
                "Tone, persona or rules the agent follows when drafting, like “British English, no emoji”"
            }
            (Some(_), false) => "Added after the inherited instructions",
            (Some(_), true) => "Replace the inherited instructions; leave empty to clear them",
        };
        let header = div()
            .flex()
            .items_end()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .child(label(c, "Instructions", overridden))
                    .child(description(c, desc)),
            )
            .when(overridden, |header| {
                header.child(reset_button(
                    c,
                    "reset-instructions",
                    cx.listener(|this, _, window, cx| {
                        let page = this.page;
                        this.update(
                            |settings| {
                                if let Page::Rule(ix) = page
                                    && let Some(rule) = settings.directories.get_mut(ix)
                                {
                                    rule.scope.instructions = None;
                                    rule.replace_instructions = false;
                                }
                            },
                            cx,
                        );
                        this.show(page, window, cx);
                    }),
                ))
            });
        let inherited_box = inherited_text.map(|(text, from)| {
            div()
                .px(px(8.))
                .py(px(6.))
                .rounded(px(6.))
                .bg(c.inset)
                .text_size(px(12.))
                .text_color(c.muted)
                .when(replace, |inherited| inherited.line_through())
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(c.faint)
                        .mb(px(2.))
                        .child(format!("Inherited from {from}")),
                )
                .child(text)
        });
        let replace_row = rule.map(|(ix, _)| {
            div().mx(px(-12.)).child(row(
                label(c, "Replace inherited", false),
                Vec::new(),
                switch(
                    c,
                    "replace-instructions",
                    replace,
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.update(
                            |settings| {
                                if let Some(rule) = settings.directories.get_mut(ix) {
                                    rule.replace_instructions = !replace;
                                }
                            },
                            cx,
                        )
                    }),
                ),
            ))
        });
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .px(px(12.))
            .py(px(7.))
            .child(header)
            .children(inherited_box)
            .child(
                div()
                    .h(px(84.))
                    .rounded(px(6.))
                    .bg(c.control)
                    .border(px(0.5))
                    .border_color(c.field_ring)
                    .overflow_hidden()
                    .child(self.instructions.clone()),
            )
            .children(replace_row)
            .into_any_element()
    }

    pub(super) fn pi_panel(&self, resolved: &Resolved, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let c = &Colors::get(cx);
        let Some(reads) = &self.pi_reads else {
            return Vec::new();
        };
        // The scope's drafts run on omp: what omp reads, with the context
        // files it reports.
        let omp_context = self.omp_context.as_ref().map(|(_, context)| context);
        let agent = if omp_context.is_some() { "omp" } else { "pi" };
        let profile = self.profile_dir(resolved);
        let (runs_with, profile_name, profile_source) = match omp_context {
            Some(_) => {
                let omp = self.omp_profile(resolved, cx);
                let runs_with = match &omp.name {
                    Some(name) => format!("OMP_PROFILE={name}"),
                    None => format!("PI_CODING_AGENT_DIR={}", self.tilde(&omp.dir)),
                };
                (
                    runs_with,
                    self.omp_profile_label(Some(&omp.dir), cx),
                    resolved.omp_profile.source,
                )
            }
            None => (
                format!("PI_CODING_AGENT_DIR={}", self.tilde(&profile)),
                self.profile_label(Some(&profile), cx),
                resolved.profile.source,
            ),
        };
        let mut rows = vec![
            row(
                div()
                    .flex()
                    .gap(px(4.))
                    .child(format!("Runs {agent} with"))
                    .child(mono(runs_with)),
                vec![description(
                    c,
                    format!(
                        "{profile_name} · {}",
                        self.source_name(profile_source, cx)
                    ),
                )],
                badge(c, "Profile", BadgeKind::Pi),
            )
            .into_any_element(),
        ];
        let (trust_text, trust_badge, trust_kind): (String, &str, BadgeKind) = match &reads.trust {
            Trust::NotNeeded => ("Nothing here needs pi's project trust".into(), "No trust needed", BadgeKind::Plain),
            Trust::Trusted { saved_for } => (
                format!("Trusted for {} in the profile's trust.json", self.tilde(saved_for)),
                "Trusted",
                BadgeKind::Pi,
            ),
            Trust::TrustedByDefault => (
                "The profile trusts every project (defaultProjectTrust: always)".into(),
                "Trusted",
                BadgeKind::Pi,
            ),
            Trust::Untrusted { saved_for } => (
                format!("Not trusted for {} in the profile's trust.json", self.tilde(saved_for)),
                "Not trusted",
                BadgeKind::Warning,
            ),
            Trust::NotDecided => (
                "pi hasn't been asked to trust this project; drafts can't ask, so pi skips its .pi/ folder".into(),
                "Not trusted",
                BadgeKind::Warning,
            ),
            Trust::Unreadable(err) => (err.clone(), "Unreadable", BadgeKind::Warning),
            Trust::NoTrust => (
                "omp has no project trust: it always reads the project's .omp/ folder".into(),
                "No trust needed",
                BadgeKind::Plain,
            ),
        };
        rows.push(
            row(
                "Project trust",
                vec![description(c, trust_text)],
                badge(c, trust_badge, trust_kind),
            )
            .into_any_element(),
        );
        if let Some(project) = &reads.project_settings {
            let detail = match &project.error {
                Some(err) => err.clone(),
                None => [
                    project.model.as_ref().map(|m| format!("model {m}")),
                    project.thinking.as_ref().map(|t| format!("thinking {t}")),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · "),
            };
            let (text, kind) = if reads.trust.loads_project() {
                ("Loaded", BadgeKind::Pi)
            } else {
                ("Skipped", BadgeKind::Plain)
            };
            rows.push(
                row(
                    mono(self.tilde(&project.path)),
                    (!detail.is_empty())
                        .then(|| description(c, detail))
                        .into_iter()
                        .collect(),
                    badge(c, text, kind),
                )
                .into_any_element(),
            );
        }
        let context_on = resolved.context_files.value;
        let context_files: &[ContextFile] = match omp_context {
            None => &reads.context_files,
            Some(OmpContext::Loaded(files)) => files,
            Some(OmpContext::Loading) => {
                rows.push(
                    row(
                        "Context files",
                        vec![description(c, "Asking omp which files it loads here…")],
                        div(),
                    )
                    .into_any_element(),
                );
                &[]
            }
            Some(OmpContext::Failed(err)) => {
                rows.push(
                    row(
                        "Context files",
                        vec![warning(c, format!("omp didn't say which it loads: {err}"))],
                        div(),
                    )
                    .into_any_element(),
                );
                &[]
            }
        };
        if matches!(omp_context, Some(OmpContext::Loaded(files)) if files.is_empty()) {
            rows.push(
                row(
                    "Context files",
                    vec![description(c, "omp loads none here")],
                    div(),
                )
                .into_any_element(),
            );
        }
        for file in context_files {
            rows.push(
                row(
                    mono(self.tilde(&file.path)),
                    vec![description(
                        c,
                        if file.from_profile {
                            "Context file from the profile"
                        } else {
                            "Context file"
                        },
                    )],
                    badge(
                        c,
                        if context_on { "Loaded" } else { "Off" },
                        if context_on {
                            BadgeKind::Pi
                        } else {
                            BadgeKind::Plain
                        },
                    ),
                )
                .into_any_element(),
            );
        }
        let mut panel = vec![
            group_title(c, format!("What {agent} reads here"))
                .child(
                    div()
                        .ml_auto()
                        .font_weight(FontWeight::NORMAL)
                        .text_color(c.faint)
                        .child("read-only"),
                )
                .into_any_element(),
            group(c, rows).into_any_element(),
        ];
        if matches!(reads.trust, Trust::NotDecided | Trust::Untrusted { .. }) {
            panel.push(
                note(
                    c,
                    format!(
                        "Trust it once by running PI_CODING_AGENT_DIR={} pi in this directory. \
                     A running draft's pi reports the status it actually used.",
                        self.tilde(&profile)
                    ),
                )
                .into_any_element(),
            );
        }
        panel
    }
}
