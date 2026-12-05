//! The Settings window: scopes in a sidebar.
//!
//! General and Selection actions hold app-wide settings. Under Agent, All
//! directories holds the defaults and each directory rule its overrides. A
//! rule's unset fields show the value they inherit and where it comes from;
//! overridden fields get a dot and a reset button. Scope changes apply to
//! drafts created afterwards; selection actions apply to every draft.

mod form;
mod general;
mod menu;
mod model_slot;
mod opencode_catalog;
mod selection_actions;
mod widgets;

use std::path::{Path, PathBuf};

use draftmux_pi_profiles::{Availability, Defaults, ModelRef, OmpProfile, availability};
use draftmux_pi_rpc::{ModelOverride, ThinkingLevel};
use draftmux_settings::{
    ALTERNATIVES, ContextFile, DraftBackend, DraftingModel, Handoff, PiReads, Resolved, Rule,
    Scope, SelectionModel, Settings, Source, Trust, default_omp_profile, default_profile,
    omp_context_files, omp_reads, pi_reads, tilde_path,
};
use draftmux_storage::{OpencodeModel, Target};
use editor::{Editor, EditorEvent, EditorStyle};
use gpui::{
    Anchor, AnyElement, App, Context, Entity, FocusHandle, Focusable, FontWeight, Global,
    KeyBinding, MouseButton, PathPromptOptions, SharedString, Subscription, Task, TitlebarOptions,
    Window, WindowBackgroundAppearance, WindowBounds, WindowControlArea, WindowHandle,
    WindowOptions, actions, anchored, deferred, div, font, point, prelude::*, px, size, svg,
};

use crate::app_settings::AppSettings;
use crate::assets::{FOLDER_ICON, GEAR_ICON, GLOBE_ICON, PLUS_ICON, SPARK_ICON};
use crate::profiles::{ProfileCatalog, omp_system_prompt};
use crate::update::{self, Origin, Updater};
use draftmux_chat_ui::model_picker::{ModelList, ModelPicker, PickerEvent};
use draftmux_ui::scrollbar::{ScrollbarState, scrollbar};
use draftmux_ui::theme::{self, MONO, Palette};
use menu::*;
use model_slot::*;
use opencode_catalog::OpencodeCatalog;
use shell_env::ShellEnv;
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

pub struct SettingsWindow {
    page: Page,
    scroll: gpui::ScrollHandle,
    scrollbar: ScrollbarState,
    home: PathBuf,
    focus_handle: FocusHandle,
    menu: Option<(Field, Vec<MenuItem<Choice>>)>,
    /// The model picker open under a model field.
    picker: Option<(Slot, Entity<ModelPicker>, Subscription)>,
    /// Follows opencode's model list once the window asked for it.
    opencode_catalog: Option<Subscription>,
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
            opencode_catalog: None,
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
        if self
            .omp_context
            .as_ref()
            .is_some_and(|(read, _)| *read == key)
        {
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

    fn profile_models(&self, dir: &Path, cx: &App) -> (SharedString, ModelList) {
        let catalog = ProfileCatalog::global(cx).read(cx);
        match catalog.entry(dir) {
            Some(entry) => (entry.profile.name.clone().into(), entry.models.clone()),
            None => (
                self.tilde(dir).into(),
                ModelList::Failed("This profile folder isn't one Draftmux knows".into()),
            ),
        }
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

    /// The name of the scope's omp profile, and its models.
    fn omp_profile_models(&self, resolved: &Resolved, cx: &App) -> (SharedString, ModelList) {
        let dir = self.omp_profile_dir(resolved);
        match ProfileCatalog::global(cx).read(cx).omp_entry(&dir) {
            Some(entry) => (format!("omp {}", entry.name()).into(), entry.models.clone()),
            None => (
                self.tilde(&dir).into(),
                ModelList::Failed("This omp profile folder doesn't exist".into()),
            ),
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
}

/// The context files omp reports for a rule's directory, read by asking
/// omp, which takes a moment.
enum OmpContext {
    Loading,
    Loaded(Vec<ContextFile>),
    Failed(SharedString),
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
                                draftmux_ui::scrollbar::Source::Handle(self.scroll.clone()),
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
