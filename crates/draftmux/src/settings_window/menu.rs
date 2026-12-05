//! The form's pop-up menus: what each field offers and what choosing an
//! item does.

use super::*;

/// A field with a pop-up menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Field {
    Profile,
    OmpProfile,
    Model(Slot),
    /// The thinking level of pi's model.
    Thinking(Role),
    /// The thinking level of omp's model.
    OmpThinking(Role),
    /// The variant of opencode's model.
    Variant(Role),
    Target,
    ContextFiles,
    Alternatives,
    Backend,
    Handoff,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Choice {
    /// Unset the field.
    Inherit,
    Profile(PathBuf),
    OmpProfile(PathBuf),
    /// Follow the session's model (drafting) or the drafting model
    /// (selection).
    Follow(Slot),
    /// Open the field's model picker.
    ChooseModel(Slot),
    /// A Claude Code model, as `--model` takes it.
    Claude(Role, String),
    Thinking(Role, ThinkingLevel),
    OmpThinking(Role, ThinkingLevel),
    /// A variant of opencode's model; `None` is the model's default.
    Variant(Role, Option<String>),
    Target(Target),
    Alternatives(usize),
    Backend(DraftBackend),
    Handoff(Handoff),
}

pub(super) fn handoff_label(handoff: Handoff) -> SharedString {
    match handoff {
        Handoff::FullHistory => "Full history".into(),
        Handoff::Summary => "Summary".into(),
    }
}

pub(super) fn backend_label(backend: DraftBackend) -> SharedString {
    match backend {
        DraftBackend::Pi => "pi".into(),
        DraftBackend::Omp => "omp".into(),
        DraftBackend::SameAsSource => "Same as source".into(),
        DraftBackend::Agy => "Antigravity".into(),
    }
}

fn item(label: SharedString, checked: bool, choice: Choice) -> MenuItem<Choice> {
    MenuItem {
        label,
        checked,
        enabled: true,
        action: Some(choice),
        detail: None,
        heading: false,
        icon: None,
    }
}

fn separator() -> MenuItem<Choice> {
    MenuItem {
        label: SharedString::default(),
        checked: false,
        enabled: false,
        action: None,
        detail: None,
        heading: false,
        icon: None,
    }
}

/// An item per value. A rule checks only what it sets itself; All
/// directories checks the value in effect, built-in defaults included.
fn values<T: Copy + PartialEq>(
    values: impl IntoIterator<Item = T>,
    own: Option<T>,
    resolved: T,
    is_rule: bool,
    label: impl Fn(T) -> SharedString,
    choice: impl Fn(T) -> Choice,
) -> Vec<MenuItem<Choice>> {
    let current = if is_rule { own } else { Some(resolved) };
    values
        .into_iter()
        .map(|value| item(label(value), current == Some(value), choice(value)))
        .collect()
}

impl SettingsWindow {
    pub(super) fn open_menu(&mut self, field: Field, cx: &mut Context<Self>) {
        if self.menu.as_ref().is_some_and(|(open, _)| *open == field) {
            self.menu = None;
            return cx.notify();
        }
        self.picker = None;
        if let Field::Variant(_) = field {
            self.opencode_catalog(cx);
        }
        let items = self.menu_items(field, cx);
        self.menu = Some((field, items));
        cx.notify();
    }

    pub(super) fn menu_items(&self, field: Field, cx: &App) -> Vec<MenuItem<Choice>> {
        let own = scope(self.settings(cx), self.page)
            .cloned()
            .unwrap_or_default();
        let resolved = self.resolved(cx);
        let inherited = self.inherited(cx);
        let is_rule = inherited.is_some();
        let mut items = Vec::new();
        if let Some(inherit) = inherited
            .as_ref()
            .and_then(|inherited| self.inherit_item(field, &own, inherited, cx))
        {
            items.push(inherit);
            items.push(separator());
        }
        items.extend(match field {
            Field::Profile => self.profile_items(&own, is_rule, cx),
            Field::OmpProfile => self.omp_profile_items(&own, is_rule, cx),
            Field::Model(slot) => model_items(slot, &own, &resolved, is_rule),
            Field::Thinking(role) => {
                let current = Pi::resolved(&resolved, role).0.map(|m| m.thinking);
                ThinkingLevel::ALL
                    .into_iter()
                    .map(|level| {
                        item(
                            level.as_str().into(),
                            current == Some(level),
                            Choice::Thinking(role, level),
                        )
                    })
                    .collect()
            }
            Field::OmpThinking(role) => {
                let current = Omp::resolved(&resolved, role).0.map(|m| m.thinking);
                // omp also takes `auto`, which it resolves for each prompt.
                std::iter::once(ThinkingLevel::Auto)
                    .chain(ThinkingLevel::ALL)
                    .map(|level| {
                        item(
                            level.as_str().into(),
                            current == Some(level),
                            Choice::OmpThinking(role, level),
                        )
                    })
                    .collect()
            }
            Field::Variant(role) => variant_items(role, &resolved, cx),
            Field::Target => values(
                Target::ALL.iter().copied(),
                own.target,
                resolved.target.value,
                is_rule,
                |target| target.label().into(),
                Choice::Target,
            ),
            Field::Alternatives => {
                let current = self.settings(cx).alternatives();
                ALTERNATIVES
                    .map(|count| {
                        item(
                            count.to_string().into(),
                            count == current,
                            Choice::Alternatives(count),
                        )
                    })
                    .collect()
            }
            Field::Backend => values(
                [
                    DraftBackend::SameAsSource,
                    DraftBackend::Pi,
                    DraftBackend::Omp,
                    DraftBackend::Agy,
                ],
                own.backend,
                resolved.backend.value,
                is_rule,
                backend_label,
                Choice::Backend,
            ),
            Field::Handoff => values(
                [Handoff::FullHistory, Handoff::Summary],
                own.handoff,
                resolved.handoff.value,
                is_rule,
                handoff_label,
                Choice::Handoff,
            ),
            Field::ContextFiles => Vec::new(),
        });
        items
    }

    /// On a rule page, the item that unsets `field`, naming what it
    /// inherits; checked while the rule doesn't set it.
    fn inherit_item(
        &self,
        field: Field,
        own: &Scope,
        inherited: &Resolved,
        cx: &App,
    ) -> Option<MenuItem<Choice>> {
        let (value, unset) = match field {
            Field::Profile => (
                self.profile_label(inherited.profile.value.as_deref(), cx),
                own.profile.is_none(),
            ),
            Field::OmpProfile => (
                self.omp_profile_label(inherited.omp_profile.value.as_deref(), cx),
                own.omp_profile.is_none(),
            ),
            Field::Model(slot) => (slot.label(inherited), !slot.is_set(own)),
            Field::Target => (inherited.target.value.label().into(), own.target.is_none()),
            Field::Backend => (
                backend_label(inherited.backend.value),
                own.backend.is_none(),
            ),
            Field::Handoff => (
                handoff_label(inherited.handoff.value),
                own.handoff.is_none(),
            ),
            Field::Thinking(_)
            | Field::OmpThinking(_)
            | Field::Variant(_)
            | Field::ContextFiles
            | Field::Alternatives => {
                return None;
            }
        };
        Some(item(
            format!("Inherit ({value})").into(),
            unset,
            Choice::Inherit,
        ))
    }

    fn profile_items(&self, own: &Scope, is_rule: bool, cx: &App) -> Vec<MenuItem<Choice>> {
        let mut items = Vec::new();
        if !is_rule {
            items.push(item(
                format!("Default · {}", self.tilde(&default_profile(&self.home))).into(),
                own.profile.is_none(),
                Choice::Inherit,
            ));
            items.push(separator());
        }
        let own_dir = own
            .profile
            .as_ref()
            .map(|dir| draftmux_settings::expand_home(dir, &self.home));
        for entry in ProfileCatalog::global(cx).read(cx).entries() {
            let dir = &entry.profile.dir;
            items.push(item(
                format!("{} · {}", entry.profile.name, self.tilde(dir)).into(),
                own_dir.as_ref() == Some(dir),
                Choice::Profile(dir.clone()),
            ));
        }
        items
    }

    fn omp_profile_items(&self, own: &Scope, is_rule: bool, cx: &App) -> Vec<MenuItem<Choice>> {
        let mut items = Vec::new();
        if !is_rule {
            items.push(item(
                format!("Default · {}", self.tilde(&default_omp_profile(&self.home))).into(),
                own.omp_profile.is_none(),
                Choice::Inherit,
            ));
            items.push(separator());
        }
        let own_dir = own
            .omp_profile
            .as_ref()
            .map(|dir| draftmux_settings::expand_home(dir, &self.home));
        for entry in ProfileCatalog::global(cx).read(cx).omp_entries() {
            let dir = &entry.profile.dir;
            items.push(item(
                format!("{} · {}", entry.name(), self.tilde(dir)).into(),
                own_dir.as_ref() == Some(dir),
                Choice::OmpProfile(dir.clone()),
            ));
        }
        items
    }

    pub(super) fn choose(&mut self, choice: Choice, window: &mut Window, cx: &mut Context<Self>) {
        let Some((field, _)) = self.menu.take() else {
            return;
        };
        cx.notify();
        match choice {
            Choice::ChooseModel(slot) => self.open_picker(slot, window, cx),
            Choice::Inherit => self.reset(field, cx),
            Choice::Profile(dir) => {
                let dir = tilde_path(&dir, &self.home);
                self.update_scope(|scope| scope.profile = Some(dir), cx)
            }
            Choice::OmpProfile(dir) => {
                let dir = tilde_path(&dir, &self.home);
                self.update_scope(|scope| scope.omp_profile = Some(dir), cx)
            }
            Choice::Follow(slot) => self.update_scope(|scope| slot.follow(scope), cx),
            Choice::Claude(role, model) => self.set_model::<Claude>(role, model, cx),
            Choice::Thinking(role, thinking) => {
                if let Some(model) = Pi::resolved(&self.resolved(cx), role).0.cloned() {
                    self.set_model::<Pi>(role, ModelOverride { thinking, ..model }, cx);
                }
            }
            Choice::OmpThinking(role, thinking) => {
                if let Some(model) = Omp::resolved(&self.resolved(cx), role).0.cloned() {
                    self.set_model::<Omp>(role, ModelOverride { thinking, ..model }, cx);
                }
            }
            Choice::Variant(role, variant) => {
                if let Some(model) = Opencode::resolved(&self.resolved(cx), role).0.cloned() {
                    self.set_model::<Opencode>(role, OpencodeModel { variant, ..model }, cx);
                }
            }
            Choice::Target(target) => self.update_scope(|scope| scope.target = Some(target), cx),
            Choice::Backend(backend) => {
                self.update_scope(|scope| scope.backend = Some(backend), cx)
            }
            Choice::Handoff(handoff) => {
                self.update_scope(|scope| scope.handoff = Some(handoff), cx)
            }
            Choice::Alternatives(count) => self.update(
                |settings| {
                    settings.alternatives =
                        (count != draftmux_settings::DEFAULT_ALTERNATIVES).then_some(count)
                },
                cx,
            ),
        }
    }

    /// Removes the current scope's own value of `field`.
    pub(super) fn reset(&mut self, field: Field, cx: &mut Context<Self>) {
        self.update_scope(
            |scope| match field {
                Field::Profile => scope.profile = None,
                Field::OmpProfile => scope.omp_profile = None,
                Field::Model(slot) => slot.reset(scope),
                Field::Thinking(role) => Pi::write(scope, role, None),
                Field::OmpThinking(role) => Omp::write(scope, role, None),
                Field::Variant(role) => Opencode::write(scope, role, None),
                Field::Target => scope.target = None,
                Field::Backend => scope.backend = None,
                Field::Handoff => scope.handoff = None,
                Field::ContextFiles => scope.context_files = None,
                Field::Alternatives => {}
            },
            cx,
        );
    }
}

/// A model field's menu: follow, then Claude Code's models, or the model
/// set here and the picker.
fn model_items(
    slot: Slot,
    own: &Scope,
    resolved: &Resolved,
    is_rule: bool,
) -> Vec<MenuItem<Choice>> {
    let follows = match is_rule {
        true => slot.own_follows(own),
        false => !slot.has_model(resolved),
    };
    let mut items = vec![item(
        slot.role.follows().into(),
        follows,
        Choice::Follow(slot),
    )];
    if slot.agent == Agent::Claude {
        let current = match is_rule {
            true => Claude::own(own, slot.role).flatten(),
            false => Claude::resolved(resolved, slot.role).0,
        };
        let mut models: Vec<&str> = CLAUDE_MODELS.iter().map(|(alias, _)| *alias).collect();
        // One set by hand in settings.json.
        if let Some(other) = current.filter(|model| !models.contains(&model.as_str())) {
            models.push(other);
        }
        items.extend(models.into_iter().map(|model| {
            item(
                claude_name(model),
                current.is_some_and(|current| current == model),
                Choice::Claude(slot.role, model.to_owned()),
            )
        }));
    } else {
        if let Some(label) = slot.own_label(own) {
            items.push(item(label, true, Choice::ChooseModel(slot)));
        }
        items.push(item(
            "Choose model…".into(),
            false,
            Choice::ChooseModel(slot),
        ));
    }
    items
}

/// The variants of opencode's model, once its list is loaded, and the
/// field's own even when the list doesn't have it.
fn variant_items(role: Role, resolved: &Resolved, cx: &App) -> Vec<MenuItem<Choice>> {
    let current = Opencode::resolved(resolved, role).0;
    let variant = current.and_then(|model| model.variant.clone());
    let mut variants = vec![None];
    if let Some(model) = current
        && let Some(catalog) = OpencodeCatalog::existing(cx)
    {
        variants.extend(
            catalog
                .read(cx)
                .variants(&opencode_ref(model))
                .iter()
                .cloned()
                .map(Some),
        );
    }
    // One the list doesn't have, or before it loads.
    if !variants.contains(&variant) {
        variants.push(variant.clone());
    }
    variants
        .into_iter()
        .map(|choice| {
            item(
                variant_label(choice.as_deref()),
                choice == variant,
                Choice::Variant(role, choice),
            )
        })
        .collect()
}
