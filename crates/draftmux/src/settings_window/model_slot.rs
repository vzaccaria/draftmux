//! Each agent's drafting and selection model: the form row, its model
//! picker, and typed access to the scope fields behind it.
//!
//! pi, omp and opencode pick from a model list and add a thinking level or
//! a variant; Claude Code offers its `--model` aliases in the row's menu.

use super::*;

/// Which of an agent's two models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Drafting,
    Selection,
}

impl Role {
    fn title(self) -> &'static str {
        match self {
            Role::Drafting => "Drafting model",
            Role::Selection => "Selection model",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Role::Drafting => "Chat and draft edits",
            Role::Selection => "Alternatives and actions on selected text",
        }
    }

    /// What a slot shows when it names no model.
    pub(super) fn follows(self) -> &'static str {
        match self {
            Role::Drafting => "Same as session",
            Role::Selection => "Same as drafting",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Agent {
    Pi,
    Omp,
    Claude,
    Opencode,
}

/// One model field of the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Slot {
    pub agent: Agent,
    pub role: Role,
}

/// One agent's two model fields in a [`Scope`] and a [`Resolved`].
pub(super) trait Models {
    type Model;

    /// `None` when `scope` doesn't set the field, `Some(None)` when it
    /// follows the session or the drafting model.
    fn own(scope: &Scope, role: Role) -> Option<Option<&Self::Model>>;
    /// The model the field resolves to, `None` when it follows, and where
    /// the value comes from.
    fn resolved(resolved: &Resolved, role: Role) -> (Option<&Self::Model>, Source);
    /// Sets the field in `scope`: `None` unsets it, `Some(None)` follows.
    fn write(scope: &mut Scope, role: Role, value: Option<Option<Self::Model>>);
    fn label(model: &Self::Model) -> SharedString;
}

macro_rules! models {
    ($agent:ident, $model:ty, $drafting:ident, $selection:ident, $label:expr) => {
        pub(super) struct $agent;

        impl Models for $agent {
            type Model = $model;

            fn own(scope: &Scope, role: Role) -> Option<Option<&$model>> {
                match role {
                    Role::Drafting => scope.$drafting.as_ref().map(DraftingModel::model),
                    Role::Selection => scope.$selection.as_ref().map(SelectionModel::model),
                }
            }

            fn resolved(resolved: &Resolved, role: Role) -> (Option<&$model>, Source) {
                match role {
                    Role::Drafting => (resolved.$drafting.value.model(), resolved.$drafting.source),
                    Role::Selection => (
                        resolved.$selection.value.model(),
                        resolved.$selection.source,
                    ),
                }
            }

            fn write(scope: &mut Scope, role: Role, value: Option<Option<$model>>) {
                match role {
                    Role::Drafting => {
                        scope.$drafting = value
                            .map(|model| model.map_or(DraftingModel::Session, DraftingModel::Model))
                    }
                    Role::Selection => {
                        scope.$selection = value.map(|model| {
                            model.map_or(SelectionModel::Drafting, SelectionModel::Model)
                        })
                    }
                }
            }

            fn label(model: &$model) -> SharedString {
                $label(model)
            }
        }
    };
}

models!(
    Pi,
    ModelOverride,
    drafting_model,
    selection_model,
    |model| model_ref(model).to_string().into()
);
models!(
    Omp,
    ModelOverride,
    omp_drafting_model,
    omp_selection_model,
    |model| model_ref(model).to_string().into()
);
models!(
    Claude,
    String,
    claude_drafting_model,
    claude_selection_model,
    |model: &String| claude_name(model)
);
models!(
    Opencode,
    OpencodeModel,
    opencode_drafting_model,
    opencode_selection_model,
    |model| opencode_ref(model).to_string().into()
);

/// The name of a Claude Code model, else the model as set.
pub(super) fn claude_name(model: &str) -> SharedString {
    CLAUDE_MODELS
        .iter()
        .find(|(alias, _)| *alias == model)
        .map_or(model, |(_, name)| name)
        .to_owned()
        .into()
}

/// Runs `$body` with `$m` naming the [`Models`] of `$agent`.
macro_rules! with_models {
    ($agent:expr, $m:ident => $body:expr) => {
        match $agent {
            Agent::Pi => {
                type $m = Pi;
                $body
            }
            Agent::Omp => {
                type $m = Omp;
                $body
            }
            Agent::Claude => {
                type $m = Claude;
                $body
            }
            Agent::Opencode => {
                type $m = Opencode;
                $body
            }
        }
    };
}

impl Slot {
    /// Whether `scope` sets the field.
    pub(super) fn is_set(self, scope: &Scope) -> bool {
        with_models!(self.agent, M => M::own(scope, self.role).is_some())
    }

    /// Whether `scope` sets the field to follow.
    pub(super) fn own_follows(self, scope: &Scope) -> bool {
        with_models!(self.agent, M => matches!(M::own(scope, self.role), Some(None)))
    }

    /// The name of the model `scope` sets.
    pub(super) fn own_label(self, scope: &Scope) -> Option<SharedString> {
        with_models!(self.agent, M => M::own(scope, self.role).flatten().map(M::label))
    }

    /// Whether the field resolves to a model rather than following.
    pub(super) fn has_model(self, resolved: &Resolved) -> bool {
        with_models!(self.agent, M => M::resolved(resolved, self.role).0.is_some())
    }

    pub(super) fn source(self, resolved: &Resolved) -> Source {
        with_models!(self.agent, M => M::resolved(resolved, self.role).1)
    }

    pub(super) fn label(self, resolved: &Resolved) -> SharedString {
        with_models!(self.agent, M => match M::resolved(resolved, self.role).0 {
            Some(model) => M::label(model),
            None => self.role.follows().into(),
        })
    }

    pub(super) fn follow(self, scope: &mut Scope) {
        with_models!(self.agent, M => M::write(scope, self.role, Some(None)))
    }

    pub(super) fn reset(self, scope: &mut Scope) {
        with_models!(self.agent, M => M::write(scope, self.role, None))
    }
}

/// The Claude Code models the model menus offer, by `--model` alias.
pub(super) const CLAUDE_MODELS: &[(&str, &str)] =
    &[("opus", "Opus"), ("sonnet", "Sonnet"), ("haiku", "Haiku")];

/// What a variant field shows: the variant, else the model's default.
pub(super) fn variant_label(variant: Option<&str>) -> SharedString {
    variant.unwrap_or("Default").to_owned().into()
}

fn model_ref(model: &ModelOverride) -> ModelRef {
    ModelRef::new(&model.provider, &model.model_id)
}

/// An opencode model as the picker lists it, without its variant.
pub(super) fn opencode_ref(model: &OpencodeModel) -> ModelRef {
    ModelRef::new(&model.provider, &model.id)
}

impl SettingsWindow {
    /// Sets `M`'s `role` field in the current scope to `model`.
    pub(super) fn set_model<M: Models>(
        &mut self,
        role: Role,
        model: M::Model,
        cx: &mut Context<Self>,
    ) {
        self.update_scope(|scope| M::write(scope, role, Some(Some(model))), cx);
    }

    /// Opens the model picker of a pi, omp or opencode field.
    pub(super) fn open_picker(&mut self, slot: Slot, window: &mut Window, cx: &mut Context<Self>) {
        let resolved = self.resolved(cx);
        let (list_name, models, current) = match slot.agent {
            Agent::Pi => {
                let (profile, models) = self.profile_models(&self.profile_dir(&resolved), cx);
                let current = Pi::resolved(&resolved, slot.role).0.map(model_ref);
                (profile, models, current)
            }
            Agent::Omp => {
                let (profile, models) = self.omp_profile_models(&resolved, cx);
                let current = Omp::resolved(&resolved, slot.role).0.map(model_ref);
                (profile, models, current)
            }
            Agent::Opencode => {
                let models = self.opencode_catalog(cx).read(cx).models.clone();
                let current = Opencode::resolved(&resolved, slot.role).0.map(opencode_ref);
                ("opencode".into(), models, current)
            }
            // Claude Code's menu lists its models itself.
            Agent::Claude => return,
        };
        let picker = cx.new(|cx| {
            let mut picker = ModelPicker::new(list_name, models, cx);
            picker.set_current(current.clone(), cx);
            picker.set_configured(current, cx);
            picker
        });
        let subscription =
            cx.subscribe_in(
                &picker,
                window,
                move |this, _, event, window, cx| match event {
                    PickerEvent::Picked(picked) => {
                        this.picked(slot, picked, cx);
                        this.close_picker(window, cx);
                    }
                    PickerEvent::Dismissed => this.close_picker(window, cx),
                    PickerEvent::Retry => match slot.agent {
                        Agent::Pi => {
                            let dir = this.profile_dir(&this.resolved(cx));
                            ProfileCatalog::global(cx)
                                .update(cx, |catalog, cx| catalog.reload(&dir, cx));
                        }
                        Agent::Omp => {
                            let dir = this.omp_profile_dir(&this.resolved(cx));
                            ProfileCatalog::global(cx)
                                .update(cx, |catalog, cx| catalog.reload_omp(&dir, cx));
                        }
                        Agent::Opencode => {
                            OpencodeCatalog::global(cx).update(cx, |catalog, cx| catalog.reload(cx))
                        }
                        Agent::Claude => {}
                    },
                },
            );
        window.focus(&picker.focus_handle(cx), cx);
        self.picker = Some((slot, picker, subscription));
        cx.notify();
    }

    /// Sets the field to the model picked from its list. pi and omp keep
    /// the field's thinking level; opencode keeps its variant when the new
    /// model has it.
    fn picked(&mut self, slot: Slot, picked: &ModelRef, cx: &mut Context<Self>) {
        let role = slot.role;
        match slot.agent {
            Agent::Pi => {
                let model = ModelOverride {
                    provider: picked.provider.clone(),
                    model_id: picked.id.clone(),
                    thinking: self.default_thinking(role, cx),
                };
                self.set_model::<Pi>(role, model, cx);
            }
            Agent::Omp => {
                let model = ModelOverride {
                    provider: picked.provider.clone(),
                    model_id: picked.id.clone(),
                    thinking: self.omp_default_thinking(role, cx),
                };
                self.set_model::<Omp>(role, model, cx);
            }
            Agent::Opencode => {
                let variant = Opencode::resolved(&self.resolved(cx), role)
                    .0
                    .and_then(|model| model.variant.clone())
                    .filter(|variant| {
                        OpencodeCatalog::global(cx)
                            .read(cx)
                            .variants(picked)
                            .contains(variant)
                    });
                let model = OpencodeModel {
                    provider: picked.provider.clone(),
                    id: picked.id.clone(),
                    variant,
                };
                self.set_model::<Opencode>(role, model, cx);
            }
            Agent::Claude => {}
        }
    }

    /// opencode's model list, listed the first time it's asked for, which
    /// the window then follows.
    pub(super) fn opencode_catalog(&mut self, cx: &mut Context<Self>) -> Entity<OpencodeCatalog> {
        let catalog = OpencodeCatalog::global(cx);
        if self.opencode_catalog.is_none() {
            self.opencode_catalog = Some(cx.observe(&catalog, |this, catalog, cx| {
                if let Some((
                    Slot {
                        agent: Agent::Opencode,
                        ..
                    },
                    picker,
                    _,
                )) = &this.picker
                {
                    let models = catalog.read(cx).models.clone();
                    picker.update(cx, |picker, cx| picker.set_models(models, cx));
                }
                if let Some((field @ Field::Variant(_), _)) = this.menu {
                    let items = this.menu_items(field, cx);
                    this.menu = Some((field, items));
                }
                cx.notify();
            }));
        }
        catalog
    }

    /// The thinking level a newly picked pi model starts on: the field's
    /// current one, else the profile's default, else medium.
    fn default_thinking(&self, role: Role, cx: &App) -> ThinkingLevel {
        let resolved = self.resolved(cx);
        if let Some(model) = Pi::resolved(&resolved, role).0 {
            return model.thinking;
        }
        ProfileCatalog::global(cx)
            .read(cx)
            .entry(&self.profile_dir(&resolved))
            .and_then(|entry| entry.defaults.as_ref().ok()?.thinking_level.as_deref())
            .and_then(ThinkingLevel::parse)
            .unwrap_or(ThinkingLevel::Medium)
    }

    /// The thinking level a newly picked omp model starts on: the field's
    /// current one, else the omp profile's default, which can be `auto`,
    /// else medium.
    fn omp_default_thinking(&self, role: Role, cx: &App) -> ThinkingLevel {
        let resolved = self.resolved(cx);
        if let Some(model) = Omp::resolved(&resolved, role).0 {
            return model.thinking;
        }
        ProfileCatalog::global(cx)
            .read(cx)
            .omp_entry(&self.omp_profile_dir(&resolved))
            .and_then(|entry| {
                entry
                    .defaults
                    .as_ref()?
                    .as_ref()
                    .ok()?
                    .thinking_level
                    .clone()
            })
            .as_deref()
            .and_then(ThinkingLevel::parse)
            .unwrap_or(ThinkingLevel::Medium)
    }

    pub(super) fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker = None;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// Follows the profile's model list in an open pi or omp picker.
    pub(super) fn refresh_picker_models(&mut self, cx: &mut Context<Self>) {
        let Some((slot, picker, _)) = &self.picker else {
            return;
        };
        let resolved = self.resolved(cx);
        let models = match slot.agent {
            Agent::Pi => self.profile_models(&self.profile_dir(&resolved), cx).1,
            Agent::Omp => self.omp_profile_models(&resolved, cx).1,
            Agent::Claude | Agent::Opencode => return,
        };
        picker.update(cx, |picker, cx| picker.set_models(models, cx));
    }

    /// Why the field's model can't run: one its list doesn't have. Claude
    /// Code's aren't checked, and opencode's only once its list is loaded.
    fn missing_model(&self, slot: Slot, resolved: &Resolved, cx: &App) -> Option<String> {
        match slot.agent {
            Agent::Pi => {
                let model = model_ref(Pi::resolved(resolved, slot.role).0?);
                let (profile, models) = self.profile_models(&self.profile_dir(resolved), cx);
                let list = models.loaded()?;
                (availability(Some(list), &model) == Availability::Missing)
                    .then(|| format!("{model} isn't available in the {profile} profile"))
            }
            Agent::Omp => {
                let model = model_ref(Omp::resolved(resolved, slot.role).0?);
                let (profile, models) = self.omp_profile_models(resolved, cx);
                let list = models.loaded()?;
                (availability(Some(list), &model) == Availability::Missing)
                    .then(|| format!("{model} isn't available in the {profile} profile"))
            }
            Agent::Opencode => {
                let model = opencode_ref(Opencode::resolved(resolved, slot.role).0?);
                let catalog = OpencodeCatalog::existing(cx)?;
                let list = catalog.read(cx).models.loaded()?;
                (availability(Some(list), &model) == Availability::Missing)
                    .then(|| format!("{model} isn't available in opencode"))
            }
            Agent::Claude => None,
        }
    }

    /// A model field's row: its menu, and for pi or omp a thinking level or
    /// for opencode a variant beside it.
    pub(super) fn model_row(
        &self,
        slot: Slot,
        own: &Scope,
        resolved: &Resolved,
        inherited: Option<&Resolved>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let c = &Colors::get(cx);
        let role = slot.role;
        let set = slot.is_set(own);
        let mut notes = vec![description(c, role.description())];
        if !slot.has_model(resolved) {
            if slot
                != (Slot {
                    agent: Agent::Claude,
                    role: Role::Selection,
                })
            {
                notes.push(
                    div()
                        .mt(px(2.))
                        .child(source_tag(c, "Keeps the prompt cache", true))
                        .into_any_element(),
                );
            }
        } else if let Some(missing) = self.missing_model(slot, resolved, cx) {
            notes.push(warning(c, missing));
        } else if role == Role::Drafting {
            notes.push(description(
                c,
                "New drafts switch to this model, so their first reply re-reads the \
                 conversation without the cache",
            ));
        }
        let secondary = match slot.agent {
            Agent::Pi => Some((
                Field::Thinking(role),
                Pi::resolved(resolved, role)
                    .0
                    .map(|model| SharedString::from(model.thinking.as_str())),
            )),
            Agent::Omp => Some((
                Field::OmpThinking(role),
                Omp::resolved(resolved, role)
                    .0
                    .map(|model| SharedString::from(model.thinking.as_str())),
            )),
            Agent::Opencode => Some((
                Field::Variant(role),
                Opencode::resolved(resolved, role)
                    .0
                    .map(|model| variant_label(model.variant.as_deref())),
            )),
            Agent::Claude => None,
        };
        let menu = self.popup(
            Field::Model(slot),
            slot.label(resolved),
            !set,
            Some(190.),
            cx,
        );
        let control = match secondary {
            None => menu,
            Some((field, value)) => {
                let secondary = match value {
                    Some(value) => {
                        self.popup(field, value, !set && inherited.is_some(), Some(96.), cx)
                    }
                    None => div()
                        .w(px(96.))
                        .h(px(22.))
                        .flex()
                        .items_center()
                        .px(px(8.))
                        .text_color(c.faint)
                        .child("—")
                        .into_any_element(),
                };
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(menu)
                    .child(secondary)
                    .into_any_element()
            }
        };
        self.scoped_row(
            Field::Model(slot),
            role.title(),
            notes,
            set,
            inherited.map(|i| slot.source(i)),
            control,
            cx,
        )
    }
}
