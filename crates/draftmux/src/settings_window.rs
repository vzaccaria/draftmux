//! The Settings window: scopes in a sidebar.
//!
//! General and Selection actions hold app-wide settings. Under Agent, All
//! directories holds the defaults and each directory rule its overrides. A
//! rule's unset fields show the value they inherit and where it comes from;
//! overridden fields get a dot and a reset button. Scope changes apply to
//! drafts created afterwards; selection actions apply to every draft.

mod selection_actions;
mod widgets;

use std::path::{Path, PathBuf};

use draftmux_pi_profiles::{Availability, Defaults, ModelRef, OmpProfile, availability};
use draftmux_pi_rpc::{ModelOverride, ThinkingLevel};
use draftmux_settings::{
    ALTERNATIVES, ClaudeDraftingModel, ClaudeSelectionModel, ContextFile, DraftBackend,
    DraftingModel, Handoff, PiReads, Resolved, Rule, Scope, SelectionModel, Settings, Source,
    Trust, default_omp_profile, default_profile, omp_context_files, omp_reads, pi_reads,
    tilde_path,
};
use draftmux_storage::Target;
use editor::{Editor, EditorEvent, EditorStyle};
use gpui::{
    Anchor, AnyElement, App, Context, Entity, FocusHandle, Focusable, FontWeight, Global,
    KeyBinding, MouseButton, PathPromptOptions, SharedString, Subscription, Task, TitlebarOptions,
    Window, WindowBackgroundAppearance, WindowBounds, WindowControlArea, WindowHandle,
    WindowOptions, actions, anchored, deferred, div, font, point, prelude::*, px, size, svg,
};
use shell_env::ShellEnv;

use crate::app_settings::AppSettings;
use crate::assets::{FOLDER_ICON, GEAR_ICON, GLOBE_ICON, PLUS_ICON, SPARK_ICON};
use crate::model_picker::{ModelPicker, PickerEvent};
use crate::profiles::{ModelList, ProfileCatalog, omp_system_prompt};
use crate::scrollbar::{ScrollbarState, scrollbar};
use crate::theme::{self, MONO, Palette};
use crate::update::{self, Origin, Updater};
use widgets::*;

actions!(settings, [OpenSettings, CloseSettings]);

const SIDEBAR_WIDTH: f32 = 210.;
const HEADER_HEIGHT: f32 = 52.;

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(editor::secondary!(","), OpenSettings, None),
        KeyBinding::new(editor::secondary!("w"), CloseSettings, Some("Settings")),
    ]);
    cx.on_action(|_: &OpenSettings, cx| open(cx));
}

struct OpenWindow(WindowHandle<SettingsWindow>);

impl Global for OpenWindow {}

/// Opens the Settings window, or brings it to the front.
pub fn open(cx: &mut App) {
    if let Some(handle) = cx.try_global::<OpenWindow>().map(|open| open.0)
        && crate::single_window::activate(handle, cx)
    {
        return;
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::centered(size(px(760.), px(600.)), cx)),
        window_min_size: Some(size(px(640.), px(420.))),
        titlebar: Some(TitlebarOptions {
            title: Some("Settings".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(16.), px(18.))),
        }),
        window_background: WindowBackgroundAppearance::Blurred,
        app_owns_titlebar_drag: true,
        ..Default::default()
    };
    match cx.open_window(crate::platform::window_options(options), |window, cx| {
        cx.new(|cx| SettingsWindow::new(window, cx))
    }) {
        Ok(handle) => cx.set_global(OpenWindow(handle)),
        Err(err) => eprintln!("draftmux: couldn't open the Settings window: {err:#}"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    General,
    Actions,
    Defaults,
    /// Index into `Settings::directories`.
    Rule(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelField {
    Drafting,
    Selection,
    OmpDrafting,
    OmpSelection,
}

/// A field with a pop-up menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Profile,
    OmpProfile,
    Model(ModelField),
    Thinking(ModelField),
    Target,
    ContextFiles,
    Alternatives,
    Backend,
    Handoff,
    ClaudeDrafting,
    ClaudeSelection,
}

/// The Claude Code models the model menus offer, by `--model` alias.
const CLAUDE_MODELS: &[(&str, &str)] =
    &[("opus", "Opus"), ("sonnet", "Sonnet"), ("haiku", "Haiku")];

/// The name of a Claude Code model, else `follows`.
fn claude_model_label(model: Option<&str>, follows: &'static str) -> SharedString {
    match model {
        None => follows.into(),
        Some(model) => CLAUDE_MODELS
            .iter()
            .find(|(alias, _)| *alias == model)
            .map_or(model, |(_, name)| name)
            .to_owned()
            .into(),
    }
}

/// What the Claude drafting model field shows.
fn claude_drafting_label(model: &ClaudeDraftingModel) -> SharedString {
    claude_model_label(model.model(), "Same as session")
}

/// What the Claude selection model field shows.
fn claude_selection_label(model: &ClaudeSelectionModel) -> SharedString {
    claude_model_label(model.model(), "Same as drafting")
}

fn handoff_label(handoff: Handoff) -> SharedString {
    match handoff {
        Handoff::FullHistory => "Full history".into(),
        Handoff::Summary => "Summary".into(),
    }
}

fn backend_label(backend: DraftBackend) -> SharedString {
    match backend {
        DraftBackend::Pi => "pi".into(),
        DraftBackend::Omp => "omp".into(),
        DraftBackend::SameAsSource => "Same as source".into(),
    }
}

impl ModelField {
    /// A field of drafts on omp, whose models come from an omp profile.
    fn omp(self) -> bool {
        matches!(self, ModelField::OmpDrafting | ModelField::OmpSelection)
    }

    fn drafting(self) -> bool {
        matches!(self, ModelField::Drafting | ModelField::OmpDrafting)
    }

    /// Whether `scope` sets the field.
    fn is_set(self, scope: &Scope) -> bool {
        match self {
            ModelField::Drafting => scope.drafting_model.is_some(),
            ModelField::Selection => scope.selection_model.is_some(),
            ModelField::OmpDrafting => scope.omp_drafting_model.is_some(),
            ModelField::OmpSelection => scope.omp_selection_model.is_some(),
        }
    }

    /// The model `scope` names for the field.
    fn own_model(self, scope: &Scope) -> Option<&ModelOverride> {
        match self {
            ModelField::Drafting => scope.drafting_model.as_ref()?.model(),
            ModelField::Selection => scope.selection_model.as_ref()?.model(),
            ModelField::OmpDrafting => scope.omp_drafting_model.as_ref()?.model(),
            ModelField::OmpSelection => scope.omp_selection_model.as_ref()?.model(),
        }
    }

    /// The model the field resolves to; `None` follows the session.
    fn model(self, resolved: &Resolved) -> Option<&ModelOverride> {
        match self {
            ModelField::Drafting => resolved.drafting_model.value.model(),
            ModelField::Selection => resolved.selection_model.value.model(),
            ModelField::OmpDrafting => resolved.omp_drafting_model.value.model(),
            ModelField::OmpSelection => resolved.omp_selection_model.value.model(),
        }
    }

    fn source(self, resolved: &Resolved) -> Source {
        match self {
            ModelField::Drafting => resolved.drafting_model.source,
            ModelField::Selection => resolved.selection_model.source,
            ModelField::OmpDrafting => resolved.omp_drafting_model.source,
            ModelField::OmpSelection => resolved.omp_selection_model.source,
        }
    }

    /// What the field shows when it names no model.
    fn follows(self) -> &'static str {
        match self.drafting() {
            true => "Same as session",
            false => "Same as drafting",
        }
    }

    fn label(self, resolved: &Resolved) -> SharedString {
        match self.model(resolved) {
            Some(model) => model_ref(model).to_string().into(),
            None => self.follows().into(),
        }
    }

    /// Makes the field in `scope` follow the session or the drafting model.
    fn follow(self, scope: &mut Scope) {
        match self {
            ModelField::Drafting => scope.drafting_model = Some(DraftingModel::Session),
            ModelField::Selection => scope.selection_model = Some(SelectionModel::Drafting),
            ModelField::OmpDrafting => scope.omp_drafting_model = Some(DraftingModel::Session),
            ModelField::OmpSelection => {
                scope.omp_selection_model = Some(SelectionModel::Drafting)
            }
        }
    }

    fn set(self, scope: &mut Scope, model: ModelOverride) {
        match self {
            ModelField::Drafting => scope.drafting_model = Some(DraftingModel::Model(model)),
            ModelField::Selection => scope.selection_model = Some(SelectionModel::Model(model)),
            ModelField::OmpDrafting => {
                scope.omp_drafting_model = Some(DraftingModel::Model(model))
            }
            ModelField::OmpSelection => {
                scope.omp_selection_model = Some(SelectionModel::Model(model))
            }
        }
    }

    fn reset(self, scope: &mut Scope) {
        match self {
            ModelField::Drafting => scope.drafting_model = None,
            ModelField::Selection => scope.selection_model = None,
            ModelField::OmpDrafting => scope.omp_drafting_model = None,
            ModelField::OmpSelection => scope.omp_selection_model = None,
        }
    }

    /// The thinking levels the field offers: pi's, and for omp `auto` too.
    fn levels(self) -> impl Iterator<Item = ThinkingLevel> {
        self.omp()
            .then_some(ThinkingLevel::Auto)
            .into_iter()
            .chain(ThinkingLevel::ALL)
    }
}

/// The context files omp reports for a rule's directory, read by asking
/// omp, which takes a moment.
enum OmpContext {
    Loading,
    Loaded(Vec<ContextFile>),
    Failed(SharedString),
}

#[derive(Debug, Clone, PartialEq)]
enum Choice {
    /// Unset the field.
    Inherit,
    Profile(PathBuf),
    OmpProfile(PathBuf),
    /// Follow the session's model (drafting) or the drafting model
    /// (selection).
    Follow(ModelField),
    ChooseModel(ModelField),
    Thinking(ModelField, ThinkingLevel),
    Target(Target),
    Alternatives(usize),
    Backend(DraftBackend),
    Handoff(Handoff),
    ClaudeDrafting(ClaudeDraftingModel),
    ClaudeSelection(ClaudeSelectionModel),
}

pub struct SettingsWindow {
    page: Page,
    scroll: gpui::ScrollHandle,
    scrollbar: ScrollbarState,
    home: PathBuf,
    focus_handle: FocusHandle,
    menu: Option<(Field, Vec<MenuItem<Choice>>)>,
    picker: Option<(ModelField, Entity<ModelPicker>, Subscription)>,
    instructions: Entity<Editor>,
    action_editor: Option<selection_actions::ActionEditor>,
    /// What pi, or omp when the scope's drafts run on it, reads in the
    /// current rule's directory.
    pi_reads: Option<PiReads>,
    /// The context files omp reports for the current rule's directory and
    /// omp profile, which the read is for, and the read under way.
    omp_context: Option<((PathBuf, PathBuf), OmpContext)>,
    _omp_context_read: Task<()>,
    error: Option<SharedString>,
    should_move: bool,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for SettingsWindow {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SettingsWindow {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let instructions = theme::editor(instructions_style, cx);
        let settings = AppSettings::global(cx);
        let catalog = ProfileCatalog::global(cx);
        let subscriptions = vec![
            cx.subscribe(&instructions, |this, editor, event, cx| {
                if matches!(event, EditorEvent::Edited) {
                    let text = editor.read(cx).text().to_owned();
                    this.set_instructions(text, cx);
                }
            }),
            cx.observe_in(&settings, window, |this, _, window, cx| {
                this.settings_changed(window, cx);
            }),
            cx.observe(&Updater::global(cx), |_, _, cx| cx.notify()),
            cx.observe(&catalog, |this, _, cx| {
                this.refresh_picker_models(cx);
                cx.notify();
            }),
            cx.on_release(|_, cx| {
                cx.remove_global::<OpenWindow>();
            }),
        ];
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        let mut this = Self {
            page: Page::Defaults,
            scroll: gpui::ScrollHandle::new(),
            scrollbar: ScrollbarState::default(),
            home: std::env::home_dir().unwrap_or_default(),
            focus_handle,
            menu: None,
            picker: None,
            instructions,
            action_editor: None,
            pi_reads: None,
            omp_context: None,
            _omp_context_read: Task::ready(()),
            error: None,
            should_move: false,
            _subscriptions: subscriptions,
        };
        this.show(Page::Defaults, window, cx);
        this
    }

    fn settings<'a>(&self, cx: &'a App) -> &'a Settings {
        &AppSettings::global(cx).read(cx).settings
    }

    fn show(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if self.page != page {
            self.scroll = gpui::ScrollHandle::new();
            self.scrollbar = ScrollbarState::default();
        }
        self.page = page;
        self.menu = None;
        self.picker = None;
        self.error = None;
        let text = scope(self.settings(cx), page)
            .and_then(|scope| scope.instructions.clone())
            .unwrap_or_default();
        self.instructions
            .update(cx, |editor, cx| editor.set_text(&text, cx));
        self.refresh_pi_reads(cx);
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// Follows a change to the settings, which an edit to `settings.json`
    /// outside the app can make while the window is open.
    fn settings_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Page::Rule(ix) = self.page
            && ix >= self.settings(cx).directories.len()
        {
            // The rule shown is gone.
            self.show(Page::Defaults, window, cx);
            return;
        }
        if let Some(scope) = scope(self.settings(cx), self.page) {
            let saved = scope.instructions.clone();
            let text = self.instructions.read(cx).text().to_owned();
            if (!text.trim().is_empty()).then_some(text) != saved {
                self.instructions.update(cx, |editor, cx| {
                    editor.set_text(&saved.unwrap_or_default(), cx)
                });
            }
        }
        // Action fields are a draft until Save; reloads must not replace them.
        // Saving checks the original list before applying the edit.
        self.refresh_pi_reads(cx);
        cx.notify();
    }

    /// What the current rule's drafts read in its directory: pi's preview,
    /// or omp's with the context files omp reports, asked for again only
    /// when the directory or omp profile changes.
    fn refresh_pi_reads(&mut self, cx: &mut Context<Self>) {
        let dir = match self.page {
            Page::Rule(ix) => self
                .settings(cx)
                .directories
                .get(ix)
                .map(|rule| draftmux_settings::expand_home(&rule.path, &self.home)),
            _ => None,
        };
        let resolved = self.resolved(cx);
        let Some(dir) = dir else {
            self.pi_reads = None;
            self.omp_context = None;
            self._omp_context_read = Task::ready(());
            return;
        };
        if resolved.backend.value != DraftBackend::Omp {
            self.pi_reads = Some(pi_reads(&dir, &self.profile_dir(&resolved), &self.home));
            self.omp_context = None;
            self._omp_context_read = Task::ready(());
            return;
        }
        self.pi_reads = Some(omp_reads(&dir));
        let profile = self.omp_profile(&resolved, cx);
        let key = (dir.clone(), profile.dir.clone());
        if self.omp_context.as_ref().is_some_and(|(read, _)| *read == key) {
            return;
        }
        self.omp_context = Some((key.clone(), OmpContext::Loading));
        self._omp_context_read = cx.spawn(async move |this, cx| {
            let env = cx.update(|cx| ShellEnv::ready(cx)).await;
            let read = cx
                .background_spawn(async move {
                    let omp = env.omp()?;
                    omp_system_prompt(env.command(omp), &profile, &dir)
                })
                .await;
            this.update(cx, |this, cx| {
                if let Some((read_key, context)) = &mut this.omp_context
                    && *read_key == key
                {
                    *context = match read {
                        Ok(prompt) => OmpContext::Loaded(omp_context_files(&prompt, &key.1)),
                        Err(err) => OmpContext::Failed(format!("{err:#}").into()),
                    };
                    cx.notify();
                }
            })
            .ok();
        });
    }

    /// Applies `change` to the settings and saves them.
    fn update(&mut self, change: impl FnOnce(&mut Settings), cx: &mut Context<Self>) {
        AppSettings::global(cx).update(cx, |settings, cx| settings.update(change, cx));
    }

    fn update_scope(&mut self, change: impl FnOnce(&mut Scope), cx: &mut Context<Self>) {
        let page = self.page;
        self.update(
            |settings| {
                if let Some(scope) = scope_mut(settings, page) {
                    change(scope)
                }
            },
            cx,
        );
    }

    fn set_instructions(&mut self, text: String, cx: &mut Context<Self>) {
        let own = (!text.trim().is_empty()).then_some(text);
        if scope(self.settings(cx), self.page).is_none_or(|s| s.instructions == own) {
            return;
        }
        self.update_scope(|scope| scope.instructions = own, cx);
    }

    /// The current scope's values: the defaults, or a rule's at its own
    /// directory.
    fn resolved(&self, cx: &App) -> Resolved {
        let settings = self.settings(cx);
        match self.page {
            Page::Rule(ix) if ix < settings.directories.len() => {
                settings.resolve(&settings.directories[ix].path, &self.home)
            }
            _ => settings.resolve_defaults(&self.home),
        }
    }

    /// What the current rule inherits; `None` for other pages.
    fn inherited(&self, cx: &App) -> Option<Resolved> {
        match self.page {
            Page::Rule(ix) if ix < self.settings(cx).directories.len() => {
                Some(self.settings(cx).inherited(ix, &self.home))
            }
            _ => None,
        }
    }

    /// The profile the scope runs pi with.
    fn profile_dir(&self, resolved: &Resolved) -> PathBuf {
        resolved
            .profile
            .value
            .clone()
            .unwrap_or_else(|| default_profile(&self.home))
    }

    /// The profile the scope runs omp with.
    fn omp_profile_dir(&self, resolved: &Resolved) -> PathBuf {
        resolved
            .omp_profile
            .value
            .clone()
            .unwrap_or_else(|| default_omp_profile(&self.home))
    }

    /// The omp profile at the scope's folder: one omp lists, with its name,
    /// else the folder run as is.
    fn omp_profile(&self, resolved: &Resolved, cx: &App) -> OmpProfile {
        let dir = self.omp_profile_dir(resolved);
        ProfileCatalog::global(cx)
            .read(cx)
            .omp_entry(&dir)
            .map(|entry| entry.profile.clone())
            .unwrap_or(OmpProfile { dir, name: None })
    }

    /// The name of the profile `field` lists models from, and its models.
    fn field_models(
        &self,
        field: ModelField,
        resolved: &Resolved,
        cx: &App,
    ) -> (SharedString, ModelList) {
        let catalog = ProfileCatalog::global(cx).read(cx);
        if field.omp() {
            let dir = self.omp_profile_dir(resolved);
            return match catalog.omp_entry(&dir) {
                Some(entry) => (format!("omp {}", entry.name()).into(), entry.models.clone()),
                None => (
                    self.tilde(&dir).into(),
                    ModelList::Failed("This omp profile folder doesn't exist".into()),
                ),
            };
        }
        let dir = self.profile_dir(resolved);
        match catalog.entry(&dir) {
            Some(entry) => (entry.profile.name.clone().into(), entry.models.clone()),
            None => (
                self.tilde(&dir).into(),
                ModelList::Failed("This profile folder isn't one Draftmux knows".into()),
            ),
        }
    }

    fn tilde(&self, path: &Path) -> String {
        tilde_path(path, &self.home).display().to_string()
    }

    fn source_name(&self, source: Source, cx: &App) -> SharedString {
        match source {
            Source::Builtin => "Default".into(),
            Source::AllDirectories => "All directories".into(),
            Source::Rule(ix) => self
                .settings(cx)
                .directories
                .get(ix)
                .map(|rule| rule.path.display().to_string())
                .unwrap_or_default()
                .into(),
        }
    }

    fn open_menu(&mut self, field: Field, cx: &mut Context<Self>) {
        if self.menu.as_ref().is_some_and(|(open, _)| *open == field) {
            self.menu = None;
            return cx.notify();
        }
        self.picker = None;
        let items = self.menu_items(field, cx);
        self.menu = Some((field, items));
        cx.notify();
    }

    fn menu_items(&self, field: Field, cx: &App) -> Vec<MenuItem<Choice>> {
        let item = |label: SharedString, checked: bool, choice: Choice| MenuItem {
            label,
            checked,
            enabled: true,
            action: Some(choice),
            detail: None,
            heading: false,
        };
        let separator = || MenuItem {
            label: SharedString::default(),
            checked: false,
            enabled: false,
            action: None,
            detail: None,
            heading: false,
        };
        let own = scope(self.settings(cx), self.page)
            .cloned()
            .unwrap_or_default();
        let resolved = self.resolved(cx);
        let inherited = self.inherited(cx);
        let is_rule = inherited.is_some();
        let mut items = Vec::new();
        let inherit = inherited.as_ref().and_then(|inherited| {
            let (value, unset) = match field {
                Field::Profile => (
                    self.profile_label(inherited.profile.value.as_deref(), cx),
                    own.profile.is_none(),
                ),
                Field::OmpProfile => (
                    self.omp_profile_label(inherited.omp_profile.value.as_deref(), cx),
                    own.omp_profile.is_none(),
                ),
                Field::Model(model_field) => {
                    (model_field.label(inherited), !model_field.is_set(&own))
                }
                Field::Target => (inherited.target.value.label().into(), own.target.is_none()),
                Field::Backend => (
                    backend_label(inherited.backend.value),
                    own.backend.is_none(),
                ),
                Field::Handoff => (
                    handoff_label(inherited.handoff.value),
                    own.handoff.is_none(),
                ),
                Field::ClaudeDrafting => (
                    claude_drafting_label(&inherited.claude_drafting_model.value),
                    own.claude_drafting_model.is_none(),
                ),
                Field::ClaudeSelection => (
                    claude_selection_label(&inherited.claude_selection_model.value),
                    own.claude_selection_model.is_none(),
                ),
                Field::Thinking(_) | Field::ContextFiles | Field::Alternatives => return None,
            };
            Some(item(
                format!("Inherit ({value})").into(),
                unset,
                Choice::Inherit,
            ))
        });
        if let Some(inherit) = inherit {
            items.push(inherit);
            items.push(separator());
        }
        // A rule checks only what it sets itself; All directories checks
        // the value in effect, built-in defaults included.
        match field {
            Field::Profile => {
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
            }
            Field::OmpProfile => {
                if !is_rule {
                    items.push(item(
                        format!("Default · {}", self.tilde(&default_omp_profile(&self.home)))
                            .into(),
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
            }
            Field::Model(model_field) => {
                let follows = match is_rule {
                    true => model_field.is_set(&own) && model_field.own_model(&own).is_none(),
                    false => model_field.model(&resolved).is_none(),
                };
                items.push(item(
                    model_field.follows().into(),
                    follows,
                    Choice::Follow(model_field),
                ));
                if let Some(model) = model_field.own_model(&own) {
                    items.push(item(
                        model_ref(model).to_string().into(),
                        true,
                        Choice::ChooseModel(model_field),
                    ));
                }
                items.push(item(
                    "Choose model…".into(),
                    false,
                    Choice::ChooseModel(model_field),
                ));
            }
            Field::Thinking(model_field) => {
                let current = model_field.model(&resolved).map(|m| m.thinking);
                for level in model_field.levels() {
                    items.push(item(
                        level.as_str().into(),
                        current == Some(level),
                        Choice::Thinking(model_field, level),
                    ));
                }
            }
            Field::Target => {
                for &target in Target::ALL {
                    let checked = match is_rule {
                        true => own.target == Some(target),
                        false => resolved.target.value == target,
                    };
                    items.push(item(target.label().into(), checked, Choice::Target(target)));
                }
            }
            Field::Alternatives => {
                let current = self.settings(cx).alternatives();
                for count in ALTERNATIVES {
                    items.push(item(
                        count.to_string().into(),
                        count == current,
                        Choice::Alternatives(count),
                    ));
                }
            }
            Field::Backend => {
                let current = match is_rule {
                    true => own.backend,
                    false => Some(resolved.backend.value),
                };
                for backend in [DraftBackend::SameAsSource, DraftBackend::Pi, DraftBackend::Omp] {
                    items.push(item(
                        backend_label(backend),
                        current == Some(backend),
                        Choice::Backend(backend),
                    ));
                }
            }
            Field::Handoff => {
                let current = match is_rule {
                    true => own.handoff,
                    false => Some(resolved.handoff.value),
                };
                for handoff in [Handoff::FullHistory, Handoff::Summary] {
                    items.push(item(
                        handoff_label(handoff),
                        current == Some(handoff),
                        Choice::Handoff(handoff),
                    ));
                }
            }
            Field::ClaudeDrafting => {
                let current = match is_rule {
                    true => own.claude_drafting_model.as_ref(),
                    false => Some(&resolved.claude_drafting_model.value),
                };
                let mut choices = vec![ClaudeDraftingModel::Session];
                choices.extend(
                    CLAUDE_MODELS
                        .iter()
                        .map(|(alias, _)| ClaudeDraftingModel::Model((*alias).into())),
                );
                // One set by hand in settings.json.
                if let Some(other) = current.filter(|model| !choices.contains(model)) {
                    choices.push(other.clone());
                }
                for choice in choices {
                    items.push(item(
                        claude_drafting_label(&choice),
                        current == Some(&choice),
                        Choice::ClaudeDrafting(choice),
                    ));
                }
            }
            Field::ClaudeSelection => {
                let current = match is_rule {
                    true => own.claude_selection_model.as_ref(),
                    false => Some(&resolved.claude_selection_model.value),
                };
                let mut choices = vec![ClaudeSelectionModel::Drafting];
                choices.extend(
                    CLAUDE_MODELS
                        .iter()
                        .map(|(alias, _)| ClaudeSelectionModel::Model((*alias).into())),
                );
                // One set by hand in settings.json.
                if let Some(other) = current.filter(|model| !choices.contains(model)) {
                    choices.push(other.clone());
                }
                for choice in choices {
                    items.push(item(
                        claude_selection_label(&choice),
                        current == Some(&choice),
                        Choice::ClaudeSelection(choice),
                    ));
                }
            }
            Field::ContextFiles => {}
        }
        items
    }

    fn choose(&mut self, choice: Choice, window: &mut Window, cx: &mut Context<Self>) {
        let Some((field, _)) = self.menu.take() else {
            return;
        };
        cx.notify();
        match choice {
            Choice::ChooseModel(model_field) => self.open_picker(model_field, window, cx),
            Choice::Inherit => self.reset(field, cx),
            Choice::Profile(dir) => {
                let dir = tilde_path(&dir, &self.home);
                self.update_scope(|scope| scope.profile = Some(dir), cx)
            }
            Choice::OmpProfile(dir) => {
                let dir = tilde_path(&dir, &self.home);
                self.update_scope(|scope| scope.omp_profile = Some(dir), cx)
            }
            Choice::Follow(model_field) => self.update_scope(|scope| model_field.follow(scope), cx),
            Choice::Thinking(model_field, level) => {
                if let Some(model) = model_field.model(&self.resolved(cx)).cloned() {
                    self.set_model(
                        model_field,
                        ModelOverride {
                            thinking: level,
                            ..model
                        },
                        cx,
                    );
                }
            }
            Choice::Target(target) => self.update_scope(|scope| scope.target = Some(target), cx),
            Choice::Backend(backend) => {
                self.update_scope(|scope| scope.backend = Some(backend), cx)
            }
            Choice::Handoff(handoff) => {
                self.update_scope(|scope| scope.handoff = Some(handoff), cx)
            }
            Choice::ClaudeDrafting(model) => {
                self.update_scope(|scope| scope.claude_drafting_model = Some(model), cx)
            }
            Choice::ClaudeSelection(model) => {
                self.update_scope(|scope| scope.claude_selection_model = Some(model), cx)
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

    fn set_model(&mut self, field: ModelField, model: ModelOverride, cx: &mut Context<Self>) {
        self.update_scope(|scope| field.set(scope, model), cx);
    }

    /// Removes the current scope's own value of `field`.
    fn reset(&mut self, field: Field, cx: &mut Context<Self>) {
        self.update_scope(
            |scope| match field {
                Field::Profile => scope.profile = None,
                Field::OmpProfile => scope.omp_profile = None,
                Field::Model(model_field) | Field::Thinking(model_field) => model_field.reset(scope),
                Field::Target => scope.target = None,
                Field::Backend => scope.backend = None,
                Field::Handoff => scope.handoff = None,
                Field::ClaudeDrafting => scope.claude_drafting_model = None,
                Field::ClaudeSelection => scope.claude_selection_model = None,
                Field::ContextFiles => scope.context_files = None,
                Field::Alternatives => {}
            },
            cx,
        );
    }

    fn open_picker(&mut self, field: ModelField, window: &mut Window, cx: &mut Context<Self>) {
        let resolved = self.resolved(cx);
        let (profile_name, models) = self.field_models(field, &resolved, cx);
        let current = field.model(&resolved).map(model_ref);
        let picker = cx.new(|cx| {
            let mut picker = ModelPicker::new(profile_name, models, cx);
            picker.set_current(current.clone(), cx);
            picker.set_configured(current, cx);
            picker
        });
        let subscription =
            cx.subscribe_in(
                &picker,
                window,
                move |this, _, event, window, cx| match event {
                    PickerEvent::Picked(model) => {
                        let thinking = this.default_thinking(field, cx);
                        let model = ModelOverride {
                            provider: model.provider.clone(),
                            model_id: model.id.clone(),
                            thinking,
                        };
                        this.set_model(field, model, cx);
                        this.close_picker(window, cx);
                    }
                    PickerEvent::Dismissed => this.close_picker(window, cx),
                    PickerEvent::Retry => this.reload_models(field, cx),
                },
            );
        window.focus(&picker.focus_handle(cx), cx);
        self.picker = Some((field, picker, subscription));
        cx.notify();
    }

    /// Lists again the models of the profile `field` picks from.
    fn reload_models(&mut self, field: ModelField, cx: &mut Context<Self>) {
        let resolved = self.resolved(cx);
        let catalog = ProfileCatalog::global(cx);
        if field.omp() {
            let dir = self.omp_profile_dir(&resolved);
            catalog.update(cx, |catalog, cx| catalog.reload_omp(&dir, cx));
        } else {
            let dir = self.profile_dir(&resolved);
            catalog.update(cx, |catalog, cx| catalog.reload(&dir, cx));
        }
    }

    /// The thinking level a newly picked model starts on: the field's
    /// current one, else the profile's default, else medium. Only omp's
    /// fields take `auto`.
    fn default_thinking(&self, field: ModelField, cx: &App) -> ThinkingLevel {
        let resolved = self.resolved(cx);
        if let Some(model) = field.model(&resolved) {
            return model.thinking;
        }
        let catalog = ProfileCatalog::global(cx).read(cx);
        let level = match field.omp() {
            true => catalog
                .omp_entry(&self.omp_profile_dir(&resolved))
                .and_then(|entry| entry.defaults.as_ref()?.as_ref().ok()?.thinking_level.clone()),
            false => catalog
                .entry(&self.profile_dir(&resolved))
                .and_then(|entry| entry.defaults.as_ref().ok()?.thinking_level.clone()),
        };
        level
            .as_deref()
            .and_then(ThinkingLevel::parse)
            .filter(|&level| field.omp() || level != ThinkingLevel::Auto)
            .unwrap_or(ThinkingLevel::Medium)
    }

    fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker = None;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn refresh_picker_models(&mut self, cx: &mut Context<Self>) {
        if let Some((field, picker, _)) = &self.picker {
            let (_, models) = self.field_models(*field, &self.resolved(cx), cx);
            picker.update(cx, |picker, cx| picker.set_models(models, cx));
        }
    }

    fn add_directory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dir = pick_folder("Add", cx);
        cx.spawn_in(window, async move |this, cx| {
            let Some(dir) = dir.await else { return };
            this.update_in(cx, |this, window, cx| {
                // A folder that already has a rule opens it instead.
                let ix = match this.settings(cx).rule_for(&dir, &this.home) {
                    Some(ix) => ix,
                    None => {
                        let path = tilde_path(&dir, &this.home);
                        this.update(|settings| settings.directories.push(Rule::new(path)), cx);
                        this.settings(cx).directories.len() - 1
                    }
                };
                this.show(Page::Rule(ix), window, cx);
            })
            .ok();
        })
        .detach();
    }

    fn add_profile(&mut self, cx: &mut Context<Self>) {
        let dir = pick_folder("Add profile", cx);
        cx.spawn(async move |this, cx| {
            let Some(dir) = dir.await else { return };
            this.update(cx, |this, cx| {
                let added =
                    ProfileCatalog::global(cx).update(cx, |catalog, cx| catalog.add(&dir, cx));
                this.error = added.err().map(|err| format!("{err:#}").into());
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn remove_rule(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.update(
            |settings| {
                if ix < settings.directories.len() {
                    settings.directories.remove(ix);
                }
            },
            cx,
        );
        self.show(Page::Defaults, window, cx);
    }

    fn profile_label(&self, dir: Option<&Path>, cx: &App) -> SharedString {
        let dir = dir.map_or_else(|| default_profile(&self.home), Path::to_owned);
        let catalog = ProfileCatalog::global(cx).read(cx);
        match catalog.entry(&dir) {
            Some(entry) => format!("{} · {}", entry.profile.name, self.tilde(&dir)).into(),
            None => self.tilde(&dir).into(),
        }
    }

    fn omp_profile_label(&self, dir: Option<&Path>, cx: &App) -> SharedString {
        let dir = dir.map_or_else(|| default_omp_profile(&self.home), Path::to_owned);
        let catalog = ProfileCatalog::global(cx).read(cx);
        match catalog.omp_entry(&dir) {
            Some(entry) => format!("{} · {}", entry.name(), self.tilde(&dir)).into(),
            None => self.tilde(&dir).into(),
        }
    }
}

/// Gives each page its own scroll position.
fn page_key(page: Page) -> usize {
    match page {
        Page::General => 0,
        Page::Actions => 1,
        Page::Defaults => 2,
        Page::Rule(ix) => 3 + ix,
    }
}

fn scope(settings: &Settings, page: Page) -> Option<&Scope> {
    match page {
        Page::Defaults => Some(&settings.defaults),
        Page::Rule(ix) => settings.directories.get(ix).map(|rule| &rule.scope),
        _ => None,
    }
}

fn scope_mut(settings: &mut Settings, page: Page) -> Option<&mut Scope> {
    match page {
        Page::Defaults => Some(&mut settings.defaults),
        Page::Rule(ix) => settings.directories.get_mut(ix).map(|rule| &mut rule.scope),
        _ => None,
    }
}

/// Asks for one folder; `None` when cancelled.
fn pick_folder(prompt: &'static str, cx: &App) -> impl Future<Output = Option<PathBuf>> + use<> {
    let paths = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some(prompt.into()),
    });
    async move { paths.await.ok()?.ok()??.into_iter().next() }
}

fn model_ref(model: &ModelOverride) -> ModelRef {
    ModelRef::new(&model.provider, &model.model_id)
}

/// A profile's default model and thinking level, or why they couldn't be
/// read.
fn defaults_text(defaults: &Result<Defaults, SharedString>) -> String {
    match defaults {
        Ok(defaults) => match (&defaults.model, &defaults.thinking_level) {
            (Some(model), Some(level)) => format!("Default {model}, {level} thinking"),
            (Some(model), None) => format!("Default {model}"),
            _ => "No default model".to_owned(),
        },
        Err(err) => err.to_string(),
    }
}

/// How many models a profile lists and from which providers.
fn models_text(models: &ModelList) -> String {
    match models {
        ModelList::Loading => "Listing models…".to_owned(),
        ModelList::Failed(err) => err.to_string(),
        ModelList::Loaded(models) => {
            let mut providers: Vec<&str> = models.iter().map(|m| m.provider.as_str()).collect();
            providers.dedup();
            format!("{} models from {}", models.len(), providers.join(", "))
        }
    }
}

fn instructions_style(palette: &Palette) -> EditorStyle {
    EditorStyle {
        font: font(editor::platform::ui_font()),
        font_size: px(13.),
        line_height: px(13. * 1.45),
        padding_x: px(8.),
        padding_top: px(6.),
        padding_bottom: px(6.),
        text: palette.text,
        heading: palette.text,
        ..palette.editor_style()
    }
}

// Rendering.
impl SettingsWindow {
    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let c = &Colors::get(cx);
        let settings = self.settings(cx);
        let nav = |id: SharedString,
                   page: Page,
                   icon: &'static str,
                   text: SharedString,
                   count: Option<usize>,
                   mono_text: bool,
                   cx: &mut Context<Self>| {
            div()
                .id(gpui::ElementId::Name(id))
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(8.))
                .py(px(5.))
                .rounded(px(6.))
                .when(self.page == page, |nav| nav.bg(c.selected_row))
                .child(
                    svg()
                        .path(icon)
                        .size(px(15.))
                        .flex_none()
                        .text_color(c.accent),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .when(mono_text, |text| text.font_family(MONO).text_size(px(12.)))
                        .child(text),
                )
                .when_some(count.filter(|n| *n > 0), |nav, n| {
                    nav.child(
                        div()
                            .text_size(px(11.))
                            .text_color(c.faint)
                            .child(n.to_string()),
                    )
                })
                .active(|style| style.opacity(0.8))
                .on_click(cx.listener(move |this, _, window, cx| this.show(page, window, cx)))
        };
        let rules: Vec<(usize, SharedString, usize)> = settings
            .directories
            .iter()
            .enumerate()
            .map(|(ix, rule)| {
                (
                    ix,
                    rule.path.display().to_string().into(),
                    rule.override_count(),
                )
            })
            .collect();
        let mut side = div()
            .w(px(SIDEBAR_WIDTH))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .bg(c.sidebar)
            .border_r(px(0.5))
            .border_color(c.divider)
            .px(px(10.))
            .pt(px(HEADER_HEIGHT))
            .child(nav(
                "nav-general".into(),
                Page::General,
                GEAR_ICON,
                "General".into(),
                None,
                false,
                cx,
            ))
            .child(nav(
                "nav-actions".into(),
                Page::Actions,
                SPARK_ICON,
                "Selection actions".into(),
                None,
                false,
                cx,
            ))
            .child(
                div()
                    .mt(px(14.))
                    .mb(px(4.))
                    .mx(px(8.))
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c.faint)
                    .child("Agent"),
            )
            .child(nav(
                "nav-defaults".into(),
                Page::Defaults,
                GLOBE_ICON,
                "All directories".into(),
                None,
                false,
                cx,
            ));
        for (ix, path, count) in rules {
            side = side.child(nav(
                format!("nav-rule-{ix}").into(),
                Page::Rule(ix),
                FOLDER_ICON,
                path,
                Some(count),
                true,
                cx,
            ));
        }
        side.child(
            div()
                .id("nav-add")
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(8.))
                .py(px(5.))
                .rounded(px(6.))
                .text_color(c.muted)
                .child(svg().path(PLUS_ICON).size(px(15.)).text_color(c.muted))
                .child("Add directory…")
                .active(|style| style.opacity(0.8))
                .on_click(cx.listener(|this, _, window, cx| this.add_directory(window, cx))),
        )
    }

    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let c = &Colors::get(cx);
        let settings = self.settings(cx);
        let (title, sub, mono_title): (SharedString, Option<SharedString>, bool) = match self.page {
            Page::General => ("General".into(), None, false),
            Page::Actions => ("Selection actions".into(), None, false),
            Page::Defaults => (
                "All directories".into(),
                Some("Defaults for every draft".into()),
                false,
            ),
            Page::Rule(ix) => (
                settings
                    .directories
                    .get(ix)
                    .map(|r| r.path.display().to_string())
                    .unwrap_or_default()
                    .into(),
                Some("This directory and everything below it".into()),
                true,
            ),
        };
        div()
            .h(px(HEADER_HEIGHT))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(10.))
            .px(px(22.))
            .border_b(px(0.5))
            .border_color(c.divider)
            .window_control_area(WindowControlArea::Drag)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.should_move = true),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.should_move = false),
            )
            .on_mouse_move(cx.listener(|this, _, window, _| {
                if this.should_move {
                    this.should_move = false;
                    window.start_window_move();
                }
            }))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .when(mono_title, |title| title.font_family(MONO))
                    .child(title),
            )
            .when_some(sub, |header, sub| {
                header.child(div().text_size(px(12.)).text_color(c.faint).child(sub))
            })
            .when_some(
                match self.page {
                    Page::Rule(ix) => Some(ix),
                    _ => None,
                },
                |header, ix| {
                    header.child(div().ml_auto().child(push_button(
                        c,
                        "remove-rule",
                        "Remove",
                        cx.listener(move |this, _, window, cx| this.remove_rule(ix, window, cx)),
                    )))
                },
            )
    }

    /// A pop-up for `field` with its menu or model picker when open.
    fn popup(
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
    fn scoped_row(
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

    fn agent_form(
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
        let drafting = self.model_row(ModelField::Drafting, own, resolved, inherited, cx);
        let selection = self.model_row(ModelField::Selection, own, resolved, inherited, cx);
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
        let omp_drafting = self.model_row(ModelField::OmpDrafting, own, resolved, inherited, cx);
        let omp_selection = self.model_row(ModelField::OmpSelection, own, resolved, inherited, cx);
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
        let claude_drafting = self.claude_drafting_row(own, resolved, inherited, cx);
        let claude_selection = self.scoped_row(
            Field::ClaudeSelection,
            "Selection model",
            vec![description(c, "Alternatives and actions on selected text")],
            own.claude_selection_model.is_some(),
            inherited.map(|i| i.claude_selection_model.source),
            self.popup(
                Field::ClaudeSelection,
                claude_selection_label(&resolved.claude_selection_model.value),
                own.claude_selection_model.is_none(),
                Some(190.),
                cx,
            ),
            cx,
        );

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
        form
    }

    fn claude_drafting_row(
        &self,
        own: &Scope,
        resolved: &Resolved,
        inherited: Option<&Resolved>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let c = &Colors::get(cx);
        let model = &resolved.claude_drafting_model.value;
        let mut notes = vec![description(c, "Chat and draft edits")];
        notes.push(match model.model() {
            None => div()
                .mt(px(2.))
                .child(source_tag(c, "Keeps the prompt cache", true))
                .into_any_element(),
            Some(_) => description(
                c,
                "New drafts switch to this model, so their first reply re-reads the \
                 conversation without the cache",
            ),
        });
        self.scoped_row(
            Field::ClaudeDrafting,
            "Drafting model",
            notes,
            own.claude_drafting_model.is_some(),
            inherited.map(|i| i.claude_drafting_model.source),
            self.popup(
                Field::ClaudeDrafting,
                claude_drafting_label(model),
                own.claude_drafting_model.is_none(),
                Some(190.),
                cx,
            ),
            cx,
        )
    }

    fn model_row(
        &self,
        field: ModelField,
        own: &Scope,
        resolved: &Resolved,
        inherited: Option<&Resolved>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let c = &Colors::get(cx);
        let (title, desc) = match field.drafting() {
            true => ("Drafting model", "Chat and draft edits"),
            false => (
                "Selection model",
                "Alternatives and actions on selected text",
            ),
        };
        let set = field.is_set(own);
        let model = field.model(resolved);
        let mut notes = vec![description(c, desc)];
        match model {
            None => notes.push(
                div()
                    .mt(px(2.))
                    .child(source_tag(c, "Keeps the prompt cache", true))
                    .into_any_element(),
            ),
            Some(model) => {
                let (profile, models) = self.field_models(field, resolved, cx);
                if let Some(list) = models.loaded()
                    && availability(Some(list), &model_ref(model)) == Availability::Missing
                {
                    notes.push(warning(
                        c,
                        format!(
                            "{} isn't available in the {profile} profile",
                            model_ref(model)
                        ),
                    ));
                } else if field.drafting() {
                    notes.push(description(
                        c,
                        "New drafts switch to this model, so their first reply re-reads the \
                         conversation without the cache",
                    ));
                }
            }
        }
        let thinking = match model {
            Some(model) => self
                .popup(
                    Field::Thinking(field),
                    model.thinking.as_str().into(),
                    !set && inherited.is_some(),
                    Some(96.),
                    cx,
                )
                .into_any_element(),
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
        self.scoped_row(
            Field::Model(field),
            title,
            notes,
            set,
            inherited.map(|i| field.source(i)),
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(self.popup(
                    Field::Model(field),
                    field.label(resolved),
                    !set,
                    Some(190.),
                    cx,
                ))
                .child(thinking),
            cx,
        )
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

    fn pi_panel(&self, resolved: &Resolved, cx: &mut Context<Self>) -> Vec<AnyElement> {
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

    fn general_page(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let c = &Colors::get(cx);
        let catalog = ProfileCatalog::global(cx).read(cx);
        let default_profile = self.profile_label(None, cx);
        let default_omp_profile = self.omp_profile_label(None, cx);
        let mut rows: Vec<AnyElement> = catalog
            .entries()
            .iter()
            .map(|entry| {
                let defaults = defaults_text(&entry.defaults);
                let missing_default = entry.default_availability() == Some(Availability::Missing);
                let models = models_text(&entry.models);
                row(
                    div()
                        .flex()
                        .gap(px(8.))
                        .items_center()
                        .child(entry.profile.name.clone())
                        .child(
                            div()
                                .text_color(c.muted)
                                .child(mono(self.tilde(&entry.profile.dir))),
                        ),
                    vec![
                        if missing_default {
                            warning(c, format!("{defaults}, which pi doesn't list"))
                        } else {
                            description(c, defaults)
                        },
                        description(c, models),
                    ],
                    div(),
                )
                .into_any_element()
            })
            .collect();
        let mut omp_rows: Vec<AnyElement> = catalog
            .omp_entries()
            .iter()
            .map(|entry| {
                let defaults = match &entry.defaults {
                    None => "Reading the defaults…".to_owned(),
                    Some(defaults) => defaults_text(defaults),
                };
                let missing_default = entry.default_availability() == Some(Availability::Missing);
                row(
                    div()
                        .flex()
                        .gap(px(8.))
                        .items_center()
                        .child(entry.name())
                        .child(
                            div()
                                .text_color(c.muted)
                                .child(mono(self.tilde(&entry.profile.dir))),
                        ),
                    vec![
                        if missing_default {
                            warning(c, format!("{defaults}, which omp doesn't list"))
                        } else {
                            description(c, defaults)
                        },
                        description(c, models_text(&entry.models)),
                    ],
                    div(),
                )
                .into_any_element()
            })
            .collect();
        if omp_rows.is_empty() {
            omp_rows.push(
                row(
                    div().text_color(c.muted).child("No omp profiles"),
                    vec![description(
                        c,
                        "omp creates ~/.omp/agent the first time it runs",
                    )],
                    div(),
                )
                .into_any_element(),
            );
        }
        rows.push(
            row(
                div()
                    .text_color(c.muted)
                    .child("Add a profile from another folder…"),
                Vec::new(),
                push_button(
                    c,
                    "add-profile",
                    "Choose…",
                    cx.listener(|this, _, _, cx| this.add_profile(cx)),
                ),
            )
            .into_any_element(),
        );
        let data_dir = draftmux_storage::data_dir().ok();
        let config_dir = draftmux_storage::config_dir().ok();
        let shell = shell_env::ShellEnv::global(cx);
        let tool = |name: &str, path: Option<PathBuf>, use_: &str| -> AnyElement {
            row(
                name.to_owned(),
                vec![match path {
                    Some(path) => div()
                        .mt(px(2.))
                        .flex()
                        .gap(px(4.))
                        .text_size(px(11.5))
                        .text_color(c.muted)
                        .child(div().text_color(c.ok).child("●"))
                        .child(mono(self.tilde(&path)))
                        .child(format!(", {use_}"))
                        .into_any_element(),
                    None => description(
                        c,
                        match &shell {
                            None => "Reading the login shell environment…".to_owned(),
                            Some(_) => "Not found on the login shell's PATH".to_owned(),
                        },
                    ),
                }],
                div(),
            )
            .into_any_element()
        };
        let check_updates = self.settings(cx).check_for_updates.unwrap_or(true);
        let mut page = vec![
            group_title(c, "Tools").into_any_element(),
            group(c, vec![
                tool(
                    "pi",
                    shell
                        .as_ref()
                        .and_then(|env| env.pi().ok().map(Path::to_owned)),
                    "found through your login shell",
                ),
                tool(
                    "omp",
                    shell
                        .as_ref()
                        .and_then(|env| env.omp().ok().map(Path::to_owned)),
                    "found through your login shell",
                ),
            ])
            .into_any_element(),
            group_title(c, "pi profiles")
                .child(
                    div()
                        .ml_auto()
                        .font_weight(FontWeight::NORMAL)
                        .text_color(c.faint)
                        .child("found in ~/.pi*/agent"),
                )
                .into_any_element(),
            group(c, rows).into_any_element(),
            note(c, format!(
                "Defaults come from each profile's settings.json; models are what pi --list-models \
                 reports for it. A handoff keeps the profile its session file is stored in; \
                 others use the directory's pi profile setting, else {default_profile}. \
                 Draftmux never writes pi's files."
            ))
            .into_any_element(),
            group_title(c, "omp profiles")
                .child(
                    div()
                        .ml_auto()
                        .font_weight(FontWeight::NORMAL)
                        .text_color(c.faint)
                        .child("found in ~/.omp"),
                )
                .into_any_element(),
            group(c, omp_rows).into_any_element(),
            note(c, format!(
                "Defaults are what omp config list reports for each profile; models are what \
                 omp models lists. An omp session continues in the profile it is stored in; \
                 other drafts on omp use the directory's omp profile setting, else \
                 {default_omp_profile}. Draftmux never writes omp's files."
            ))
            .into_any_element(),
        ];
        page.extend([
            group_title(c, "Updates").into_any_element(),
            group(
                c,
                vec![
                    row(
                        "Check for updates automatically",
                        vec![description(
                            c,
                            "When Draftmux starts and once a day, from GitHub. A new version \
                             installs in the background and runs when you restart Draftmux",
                        )],
                        switch(
                            c,
                            "check-for-updates",
                            check_updates,
                            false,
                            cx.listener(move |this, _, _, cx| {
                                this.update(
                                    |settings| settings.check_for_updates = Some(!check_updates),
                                    cx,
                                )
                            }),
                        ),
                    )
                    .into_any_element(),
                    update_row(c, cx),
                ],
            )
            .into_any_element(),
        ]);
        page.extend([
            group_title(c, "Files").into_any_element(),
            group(
                c,
                vec![
                    row(
                        "Settings",
                        config_dir
                            .iter()
                            .map(|dir| description(c, self.tilde(&Settings::path(dir))))
                            .collect(),
                        push_button(
                            c,
                            "show-config",
                            crate::platform::REVEAL_LABEL,
                            cx.listener(|_, _, _, cx| {
                                if let Ok(dir) = draftmux_storage::config_dir() {
                                    let file = Settings::path(&dir);
                                    if file.exists() {
                                        cx.reveal_path(&file);
                                    } else if std::fs::create_dir_all(&dir).is_ok() {
                                        cx.reveal_path(&dir);
                                    }
                                }
                            }),
                        ),
                    )
                    .into_any_element(),
                    row(
                        "Drafts",
                        data_dir
                            .iter()
                            .map(|dir| description(c, self.tilde(dir)))
                            .collect(),
                        push_button(
                            c,
                            "show-data",
                            crate::platform::REVEAL_LABEL,
                            cx.listener(|_, _, _, cx| {
                                if let Ok(dir) = draftmux_storage::data_dir() {
                                    cx.reveal_path(&dir);
                                }
                            }),
                        ),
                    )
                    .into_any_element(),
                ],
            )
            .into_any_element(),
            note(
                c,
                "Everything here is saved in settings.json and profiles.json, which you can \
                 also edit by hand. Draftmux applies saved edits right away.",
            )
            .into_any_element(),
        ]);
        page
    }

    fn actions_page(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let c = &Colors::get(cx);
        let count = self.settings(cx).alternatives();
        vec![
            group_title(c, "Suggestions").into_any_element(),
            group(
                c,
                vec![
                    row(
                        label(c, "Alternatives", false),
                        vec![description(
                            c,
                            "How many suggestions each action offers, in every directory",
                        )],
                        self.popup(
                            Field::Alternatives,
                            count.to_string().into(),
                            false,
                            Some(64.),
                            cx,
                        ),
                    )
                    .into_any_element(),
                ],
            )
            .into_any_element(),
            note(
                c,
                "Selecting text in the editor offers Alternatives and your actions. Each runs \
                 as a one-off call on a copy of the draft's conversation, on pi, omp or Claude \
                 Code as the draft does, without tools and leaving no session behind, with the \
                 draft's selection model. For anything else, ask in the chat: the selection \
                 is attached to your next message.",
            )
            .into_any_element(),
            group_title(c, "Actions").into_any_element(),
            group(c, self.action_rows(cx)).into_any_element(),
        ]
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = &Colors::get(cx);
        let error = AppSettings::global(cx)
            .read(cx)
            .error()
            .or(self.error.clone());
        let mut body: Vec<AnyElement> = Vec::new();
        if let Page::Rule(ix) = self.page {
            let count = self
                .settings(cx)
                .directories
                .get(ix)
                .map_or(0, Rule::override_count);
            body.push(
                div()
                    .mx(px(4.))
                    .mb(px(-4.))
                    .text_size(px(11.5))
                    .text_color(c.muted)
                    .child(match count {
                        0 => "Nothing overridden yet. Change any setting to override it for this directory.".to_owned(),
                        1 => "1 setting overridden here; everything else inherits.".to_owned(),
                        n => format!("{n} settings overridden here; everything else inherits."),
                    })
                    .into_any_element(),
            );
        }
        body.extend(match self.page {
            Page::General => self.general_page(cx),
            Page::Actions => self.actions_page(cx),
            Page::Defaults | Page::Rule(_) => {
                let own = scope(self.settings(cx), self.page)
                    .cloned()
                    .unwrap_or_default();
                let resolved = self.resolved(cx);
                let inherited = self.inherited(cx);
                let mut form = self.agent_form(&own, &resolved, inherited.as_ref(), cx);
                form.extend(self.pi_panel(&resolved, cx));
                form
            }
        });
        let content = div()
            .size_full()
            .font_family(editor::platform::ui_font())
            .flex()
            .text_size(px(13.))
            .text_color(c.text)
            .key_context("Settings")
            .track_focus(&self.focus_handle)
            .on_action(|_: &CloseSettings, window, _| window.remove_window())
            .child(self.sidebar(cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .bg(c.window)
                    .child(self.header(cx))
                    .when_some(error, |main, error| {
                        main.child(
                            div()
                                .px(px(22.))
                                .py(px(6.))
                                .bg(c.warning_soft)
                                .text_size(px(12.))
                                .text_color(c.warning)
                                .child(error),
                        )
                    })
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .child(
                                div()
                                    .id(("settings-scroll", page_key(self.page)))
                                    .size_full()
                                    .overflow_y_scroll()
                                    .track_scroll(&self.scroll)
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .px(px(22.))
                                            .pt(px(2.))
                                            .pb(px(28.))
                                            .children(body),
                                    ),
                            )
                            .child(scrollbar(
                                crate::scrollbar::Source::Handle(self.scroll.clone()),
                                &self.scrollbar,
                            )),
                    ),
            );
        crate::platform::frame(
            content.into_any_element(),
            window,
            cx,
            Box::new(CloseSettings),
            "Settings",
        )
    }
}

/// The running version and where updating stands, with the action it waits
/// for: Check Now, Restart to Update or Open Release Page.
fn update_row(c: &Colors, cx: &mut Context<SettingsWindow>) -> AnyElement {
    let updater = Updater::global(cx);
    let (status, checked_at) = {
        let updater = updater.read(cx);
        (updater.status.clone(), updater.checked_at)
    };
    let checked = checked_at.map(|at| checked_text(at.into(), chrono::Local::now()));
    let line = |mark: Option<AnyElement>, text: SharedString, color| {
        div()
            .mt(px(2.))
            .flex()
            .items_center()
            .gap(px(5.))
            .text_size(px(11.5))
            .text_color(color)
            .children(mark)
            .child(text)
            .into_any_element()
    };
    let glyph = |glyph: &'static str, color| {
        div()
            .text_size(px(9.))
            .text_color(color)
            .child(glyph)
            .into_any_element()
    };
    let spinner = || crate::chat::spinner(c).into_any_element();
    let check_now = || {
        push_button(c, "check-now", "Check Now", move |_, _, cx| {
            Updater::global(cx).update(cx, |updater, cx| updater.check(Origin::Settings, cx));
        })
        .into_any_element()
    };
    let (description, control) = match status {
        update::Status::Idle => (
            line(
                None,
                match &checked {
                    Some(at) => format!("Last checked {at}").into(),
                    None => "Not checked yet".into(),
                },
                c.faint,
            ),
            check_now(),
        ),
        update::Status::Checking => (
            line(Some(spinner()), "Checking for updates…".into(), c.muted),
            disabled_push_button(c, "check-now", "Check Now").into_any_element(),
        ),
        update::Status::Installing(version) => (
            line(
                Some(spinner()),
                format!("Downloading Draftmux {version}…").into(),
                c.muted,
            ),
            disabled_push_button(c, "check-now", "Check Now").into_any_element(),
        ),
        update::Status::Current => (
            line(
                Some(glyph("✓", c.ok)),
                match &checked {
                    Some(at) => format!("Draftmux is up to date · checked {at}").into(),
                    None => "Draftmux is up to date".into(),
                },
                c.muted,
            ),
            check_now(),
        ),
        update::Status::Failed(message) => (line(None, message.into(), c.danger), check_now()),
        update::Status::Ready(release) => (
            div()
                .mt(px(2.))
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(5.))
                .text_size(px(11.5))
                .text_color(c.text)
                .child(glyph("●", c.accent))
                .child(format!(
                    "Draftmux {} is installed. Restart to switch to it.",
                    release.version
                ))
                .child(
                    div()
                        .id("whats-new")
                        .text_color(c.accent)
                        .hover(|link| link.underline())
                        .child("What’s New")
                        .on_click(|_, _, cx| {
                            Updater::global(cx)
                                .update(cx, |_, cx| cx.emit(update::Event::ShowOffer));
                        }),
                )
                .into_any_element(),
            primary_button(c, "restart-to-update", "Restart to Update", |_, _, cx| {
                Updater::global(cx).update(cx, |updater, cx| updater.restart(cx));
            })
            .into_any_element(),
        ),
        update::Status::Blocked { release, reason } => (
            line(Some(glyph("▲", c.warning)), reason.into(), c.muted),
            push_button(c, "release-page", "Open Release Page", move |_, _, cx| {
                cx.open_url(&release.page);
            })
            .into_any_element(),
        ),
    };
    row(
        format!("Draftmux {}", update::CURRENT_VERSION),
        vec![description],
        control,
    )
    .into_any_element()
}

/// When a check last reached GitHub, for "Last checked …": "today at 14:02",
/// "yesterday at 9:15" or "Nov 15 at 14:02".
fn checked_text(
    at: chrono::DateTime<chrono::Local>,
    now: chrono::DateTime<chrono::Local>,
) -> String {
    let time = at.format("%H:%M");
    let days = (now.date_naive() - at.date_naive()).num_days();
    match days {
        0 => format!("today at {time}"),
        1 => format!("yesterday at {time}"),
        _ => format!("{} at {time}", at.format("%b %-d")),
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Local, TimeZone as _};

    use super::checked_text;

    #[test]
    fn checked_text_names_the_day() {
        let now = Local.with_ymd_and_hms(2026, 11, 17, 21, 30, 0).unwrap();
        let at = |d, h, m| Local.with_ymd_and_hms(2026, 11, d, h, m, 0).unwrap();
        assert_eq!(checked_text(at(17, 9, 5), now), "today at 09:05");
        assert_eq!(checked_text(at(16, 23, 59), now), "yesterday at 23:59");
        assert_eq!(checked_text(at(15, 14, 2), now), "Nov 15 at 14:02");
    }
}
