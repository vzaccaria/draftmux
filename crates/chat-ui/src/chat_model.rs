//! The chat's model control: shows the model and thinking setting the
//! agent resolved for the draft's session, switches the model with a
//! [`ModelPicker`] and the thinking setting with a menu, such as a thinking
//! level, an effort or a model variant, in the words of the owner's
//! [`ModelTerms`].
//!
//! What it shows always comes from the agent: the owner passes the state of
//! each new agent process ([`Event::Ready`](draftmux_agent::Event)), and a
//! switch shows the state the agent reports after it. The model a run
//! reported using ([`State::running`]) is shown beside the one chosen.

use std::sync::Arc;
use std::time::{Duration, Instant};

use draftmux_agent::{Agent, Error, ErrorKind, Model, State};
use futures::future::BoxFuture;
use gpui::{
    Anchor, Context, Entity, FocusHandle, Focusable, MouseButton, SharedString, Subscription,
    Transformation, Window, anchored, deferred, div, percentage, point, prelude::*, px, svg,
};

use crate::model_picker::{ModelList, ModelPicker, PickerEvent};
use draftmux_ui::assets::CHEVRON_ICON;
use draftmux_ui::menu::{MenuItem, menu_panel};
use draftmux_ui::theme;

/// How the model control names an agent's model and thinking setting. The
/// owner fills it in for each kind of agent.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelTerms {
    /// Starts the model label, such as "Claude".
    pub prefix: &'static str,
    /// The label after the prefix when no model is set, such as "default
    /// model".
    pub unset: &'static str,
    /// Whether a set model's label starts with the prefix.
    pub prefix_model: bool,
    /// Whether the tooltip names a set model as `provider/id` rather than
    /// "Set to id".
    pub provider_tooltip: bool,
    /// What the tooltip says when no model is set, such as "Continues on
    /// the session's own model"; with none it only offers to switch.
    pub unset_tooltip: Option<&'static str>,
    /// What the model picker's messages call the list it shows ("isn't
    /// available in the work profile").
    pub picker_scope: SharedString,
    /// Whether the thinking setting shows only once a model is set.
    pub thinking_needs_model: bool,
    /// The thinking menu's heading, such as "Effort".
    pub thinking_heading: &'static str,
    /// The setting in tooltips and errors, such as "Thinking level".
    pub thinking_noun: &'static str,
    /// The tooltip when the model has no setting to change.
    pub no_thinking: &'static str,
    /// What the tooltip says when the agent picks the setting
    /// ([`State::thinking`] is none); with none it names the setting like
    /// any other.
    pub auto_tooltip: Option<&'static str>,
    /// What the tooltip says when the agent's own `auto` level is set, one
    /// it lists with the others and resolves for each prompt, such as omp's;
    /// none for an agent without such a level.
    pub per_prompt_tooltip: Option<&'static str>,
    /// A model listing fewer levels has no setting to change, such as 2 for
    /// an agent that lists only `off` for a model that doesn't think.
    pub min_levels: usize,
}

impl ModelTerms {
    /// The model, and the model a run used when it has another name; the
    /// model is what gets cut short when the row is narrow. `state` is none
    /// until the agent reported one.
    pub fn label(&self, state: Option<&State>) -> (String, Option<String>) {
        let prefix = self.prefix;
        let Some(state) = state else {
            return (format!("{prefix} …"), None);
        };
        match &state.model {
            None => match &state.running {
                Some(running) => (format!("{prefix} {running}"), None),
                None => (format!("{prefix} {}", self.unset), None),
            },
            Some(model) => (
                if self.prefix_model {
                    format!("{prefix} {}", model.id)
                } else {
                    model.id.clone()
                },
                state
                    .running
                    .as_ref()
                    .filter(|running| **running != model.id)
                    .cloned(),
            ),
        }
    }

    /// The model label's tooltip.
    pub fn tooltip(&self, state: Option<&State>) -> String {
        let Some(state) = state else {
            return "Click to switch the model".into();
        };
        let chosen = match &state.model {
            Some(model) if self.provider_tooltip => model.to_string(),
            Some(model) => format!("Set to {}", model.id),
            None => match self.unset_tooltip {
                Some(unset) => unset.into(),
                None => return "Click to switch the model".into(),
            },
        };
        let ran = match &state.running {
            Some(running) => format!("; its last run used {running}"),
            None => String::new(),
        };
        format!("{chosen}{ran}. Click to switch the model.")
    }

    /// The thinking setting as the footer shows it, after the model; none
    /// before the agent reported a state that has one. `default_thinking` is
    /// the agent's [`Capabilities`](draftmux_agent::Capabilities) flag.
    pub fn thinking(&self, state: Option<&State>, default_thinking: bool) -> Option<String> {
        let state = state?;
        if self.thinking_needs_model && state.model.is_none() {
            return None;
        }
        state
            .thinking
            .clone()
            .or_else(|| default_thinking.then(|| AUTO.to_owned()))
    }

    /// Whether the model takes a thinking setting but the one shown, from
    /// the `levels` it lists. Unknown counts as changeable, so a click
    /// reads the levels.
    pub fn changeable(&self, levels: Option<&[String]>) -> bool {
        levels.is_none_or(|levels| levels.len() >= self.min_levels)
    }

    /// The tooltip of the thinking setting the footer shows as `thinking`.
    pub fn thinking_tooltip(
        &self,
        state: Option<&State>,
        levels: Option<&[String]>,
        thinking: &str,
    ) -> String {
        if !self.changeable(levels) {
            return self.no_thinking.into();
        }
        let auto = state.is_some_and(|state| state.thinking.is_none());
        match (self.auto_tooltip, self.per_prompt_tooltip) {
            (Some(auto_tooltip), _) if auto => {
                format!("{auto_tooltip} Click to change it for this draft.")
            }
            (_, Some(per_prompt)) if thinking == AUTO => {
                format!("{per_prompt} Click to change it for this draft.")
            }
            _ => format!(
                "{} {thinking}. Click to change it for this draft.",
                self.thinking_noun
            ),
        }
    }

    /// What a failed thinking switch's error starts with.
    pub fn thinking_error(&self) -> String {
        format!("Couldn’t change the {}", self.thinking_noun.to_lowercase())
    }
}

pub struct ChatModel {
    agent: Arc<dyn Agent>,
    terms: ModelTerms,
    state: Option<State>,
    picker: Option<(Entity<ModelPicker>, Subscription)>,
    /// The composer, focused again when the picker closes.
    composer: FocusHandle,
    /// A model or thinking switch is under way.
    switching: bool,
    /// The thinking settings the model takes, read again with each state;
    /// none until read or when reading failed.
    levels: Option<Vec<String>>,
    /// The thinking menu is open, or opens once `levels` is read.
    menu: bool,
    /// When a press outside closed the menu. A press on its button closes
    /// the menu before the button sees it, and mustn't open it again.
    menu_closed: Option<Instant>,
    error: Option<SharedString>,
}

impl ChatModel {
    pub fn new(agent: Arc<dyn Agent>, terms: ModelTerms, composer: FocusHandle) -> Self {
        Self {
            agent,
            terms,
            state: None,
            picker: None,
            composer,
            switching: false,
            levels: None,
            menu: false,
            menu_closed: None,
            error: None,
        }
    }

    /// Shows a state the agent reported, such as the one in `Event::Ready`.
    pub fn set_state(&mut self, state: State, cx: &mut Context<Self>) {
        self.state = Some(state);
        self.load_levels(cx);
        cx.notify();
    }

    fn show(&mut self, state: Result<State, String>, cx: &mut Context<Self>) {
        match state {
            Ok(state) => {
                self.state = Some(state);
                self.error = None;
                self.load_levels(cx);
            }
            Err(err) => self.error = Some(err.into()),
        }
        cx.notify();
    }

    /// Reads the thinking settings of the model the state shows. A menu
    /// waiting for them opens once read.
    fn load_levels(&mut self, cx: &mut Context<Self>) {
        let levels = self.agent.thinking_levels();
        cx.spawn(async move |this, cx| {
            let levels = levels.await;
            this.update(cx, |this, cx| {
                match levels {
                    Ok(levels) => this.levels = Some(levels),
                    Err(err) => {
                        this.levels = None;
                        if this.menu {
                            this.menu = false;
                            this.error = Some(format!("Couldn’t list the levels: {err}").into());
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn current(&self) -> Option<&Model> {
        self.state.as_ref()?.model.as_ref()
    }

    fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker.is_some() || self.switching || !self.agent.capabilities().model_switching {
            return;
        }
        let current = self.current().cloned();
        let profile_name = self.terms.picker_scope.clone();
        let picker = cx.new(|cx| {
            let mut picker = ModelPicker::new(profile_name, ModelList::Loading, cx);
            picker.set_current(current, cx);
            picker
        });
        let subscription =
            cx.subscribe_in(&picker, window, |this, _, event, window, cx| match event {
                PickerEvent::Picked(model) => {
                    this.close(window, cx);
                    this.switch(model.clone(), cx);
                }
                PickerEvent::Dismissed => this.close(window, cx),
                PickerEvent::Retry => this.load_models(cx),
            });
        window.focus(&picker.focus_handle(cx), cx);
        self.picker = Some((picker, subscription));
        self.load_models(cx);
        cx.notify();
    }

    /// The draft's own agent lists the models: that is the list a switch
    /// accepts, including providers from the project's own config.
    fn load_models(&mut self, cx: &mut Context<Self>) {
        let Some((picker, _)) = &self.picker else {
            return;
        };
        let picker = picker.downgrade();
        picker
            .update(cx, |picker, cx| picker.set_models(ModelList::Loading, cx))
            .ok();
        let models = self.agent.available_models();
        cx.spawn(async move |_, cx| {
            let list = match models.await {
                Ok(models) => ModelList::Loaded(models.into()),
                Err(err) => ModelList::Failed(err.to_string().into()),
            };
            picker
                .update(cx, |picker, cx| picker.set_models(list, cx))
                .ok();
        })
        .detach();
    }

    /// A click outside closes the picker after the click has moved focus,
    /// so the composer gets it back only if the picker still has it.
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((picker, _)) = self.picker.take()
            && picker.focus_handle(cx).is_focused(window)
        {
            window.focus(&self.composer, cx);
        }
        cx.notify();
    }

    fn switch(&mut self, model: Model, cx: &mut Context<Self>) {
        if self.current() == Some(&model) {
            return;
        }
        let switch = self.agent.switch_model(model);
        self.apply(switch, "Couldn’t switch model", cx);
    }

    fn open_menu(&mut self, cx: &mut Context<Self>) {
        let just_closed = self
            .menu_closed
            .take()
            .is_some_and(|closed| closed.elapsed() < Duration::from_millis(100));
        if just_closed || self.switching || self.picker.is_some() {
            return;
        }
        self.menu = !self.menu;
        if self.menu && self.levels.is_none() {
            self.load_levels(cx);
        }
        cx.notify();
    }

    fn set_thinking(&mut self, level: Option<String>, cx: &mut Context<Self>) {
        self.menu = false;
        if self
            .state
            .as_ref()
            .is_some_and(|state| state.thinking == level)
        {
            cx.notify();
            return;
        }
        let set = self.agent.set_thinking(level);
        let what = self.terms.thinking_error();
        self.apply(set, what, cx);
    }

    /// Shows the state a switch resolves to, or the error after `what`.
    fn apply(
        &mut self,
        switch: BoxFuture<'static, Result<State, Error>>,
        what: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        let what = what.into();
        self.switching = true;
        self.error = None;
        cx.spawn(async move |this, cx| {
            let state = switch.await;
            this.update(cx, |this, cx| {
                this.switching = false;
                match state {
                    // The agent stopped after switching; the next
                    // process's `Ready` state shows the change.
                    Err(err) if err.kind == ErrorKind::Stopped => cx.notify(),
                    Ok(mut state) => {
                        // A thinking switch keeps the model, so the model
                        // the last run used still applies.
                        if let Some(old) =
                            this.state.as_ref().filter(|old| old.model == state.model)
                        {
                            state.running = state.running.or_else(|| old.running.clone());
                        }
                        this.show(Ok(state), cx)
                    }
                    Err(err) => this.show(Err(format!("{what}: {err}")), cx),
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn menu_items(&self) -> Vec<MenuItem<Option<String>>> {
        let current = self.state.as_ref().and_then(|state| state.thinking.clone());
        let item =
            |label: SharedString, level: Option<String>, detail: Option<&'static str>| MenuItem {
                label,
                checked: current == level,
                enabled: true,
                action: Some(level),
                detail: detail.map(Into::into),
                heading: false,
                icon: None,
            };
        let mut items = vec![MenuItem {
            label: self.terms.thinking_heading.into(),
            checked: false,
            enabled: false,
            action: None,
            detail: None,
            heading: true,
            icon: None,
        }];
        if self.agent.capabilities().default_thinking {
            items.push(item(AUTO.into(), None, Some("Model default")));
        }
        // An agent's own `auto` level is chosen for each prompt.
        let per_prompt = self.terms.per_prompt_tooltip.is_some();
        items.extend(self.levels.iter().flatten().map(|level| {
            let detail = (per_prompt && level == AUTO).then_some("Per prompt");
            item(level.clone().into(), Some(level.clone()), detail)
        }));
        items
    }
}

/// What the footer shows when the backend picks the thinking setting, and
/// the level an agent such as omp resolves for each prompt.
const AUTO: &str = "auto";

impl Render for ChatModel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *theme::palette(cx);
        let state = self.state.as_ref();
        let (model, running) = self.terms.label(state);
        let thinking = self
            .terms
            .thinking(state, self.agent.capabilities().default_thinking);
        let menu_open = self.menu && self.levels.is_some();
        div()
            .relative()
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .text_size(px(11.))
            .text_color(palette.muted)
            .child(
                div()
                    .id("chat-model")
                    .min_w_0()
                    .flex()
                    .cursor_pointer()
                    .tooltip(draftmux_ui::tooltip::text(self.terms.tooltip(state)))
                    .when(self.switching, |label| label.opacity(0.5))
                    .when(!self.switching, |label| {
                        label.active(|style| style.opacity(0.8))
                    })
                    .child(div().min_w_0().truncate().child(model))
                    .when_some(running, |label, running| {
                        // Shrinks with the model, so the footer's hints
                        // beside the label never cover it.
                        label.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .child(SharedString::from(format!(" · {running}"))),
                        )
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.menu = false;
                            this.open(window, cx)
                        }),
                    ),
            )
            .when_some(thinking, |row, thinking| {
                let levels = self.levels.as_deref();
                let changeable = self.terms.changeable(levels);
                let tooltip = self.terms.thinking_tooltip(state, levels, &thinking);
                row.child(div().flex_none().ml(px(-4.)).mr(px(-6.)).child("·"))
                    .child(
                        div()
                            .id("chat-thinking")
                            .relative()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(3.))
                            .h(px(18.))
                            .px(px(4.))
                            .rounded(px(5.))
                            .when(!menu_open, |button| {
                                button.tooltip(draftmux_ui::tooltip::text(tooltip))
                            })
                            .child(thinking)
                            .when(self.switching, |button| button.opacity(0.5))
                            .when(!changeable, |button| button.text_color(palette.faint))
                            .when(changeable, |button| {
                                button
                                    .child(
                                        svg()
                                            .path(CHEVRON_ICON)
                                            .size(px(8.))
                                            .text_color(palette.muted)
                                            .with_transformation(Transformation::rotate(
                                                percentage(0.75),
                                            )),
                                    )
                                    .cursor_pointer()
                                    .hover(|style| style.bg(palette.hover))
                                    .when(menu_open, |button| button.bg(palette.hover))
                                    .active(|style| style.opacity(0.8))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.open_menu(cx)
                                        }),
                                    )
                            })
                            .when(menu_open, |button| {
                                let pick = cx.entity().downgrade();
                                let dismiss = cx.entity().downgrade();
                                button.child(
                                    div()
                                        .absolute()
                                        .bottom_full()
                                        .left_0()
                                        .mb_1()
                                        .child(deferred(
                                            anchored()
                                                .anchor(Anchor::BottomLeft)
                                                .snap_to_window_with_margin(px(8.))
                                                .child(menu_panel(
                                                    &palette,
                                                    &self.menu_items(),
                                                    move |level, _, cx| {
                                                        pick.update(cx, |this, cx| {
                                                            this.set_thinking(level, cx)
                                                        })
                                                        .ok();
                                                    },
                                                    move |_, cx| {
                                                        dismiss
                                                            .update(cx, |this, cx| {
                                                                this.menu = false;
                                                                this.menu_closed =
                                                                    Some(Instant::now());
                                                                cx.notify();
                                                            })
                                                            .ok();
                                                    },
                                                )),
                                        )),
                                )
                            }),
                    )
            })
            .when_some(self.error.clone(), |row, error| {
                row.child(div().truncate().text_color(palette.danger).child(error))
            })
            .when_some(self.picker.as_ref(), |row, (picker, _)| {
                row.child(deferred(
                    anchored()
                        .anchor(Anchor::BottomLeft)
                        .offset(point(px(-8.), px(-6.)))
                        .child(picker.clone()),
                ))
            })
    }
}
