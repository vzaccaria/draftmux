//! The agent calls behind the popover's requests and ghost: started on the
//! draft's agent, named by their [`RequestId`], and ended by dropping them.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};

use gpui::{App, Context, Task};
use shell_env::ShellEnv;

use super::SelectionPopover;
use super::state::RequestId;
use crate::app_settings::AppSettings;
use crate::selection::{self, Action as SelectionAction, Launch, Request};

/// A running call. Dropping it cancels the call and kills the agent.
pub(super) struct Call {
    cancel: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Call {
    pub(super) fn new(cancel: Arc<AtomicBool>, task: Task<()>) -> Self {
        Self {
            cancel,
            _task: task,
        }
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// What a call has: options so far, or how it ended.
pub(super) enum Delivery {
    Preview(Vec<String>),
    Done(Result<Vec<String>, String>),
}

impl SelectionPopover {
    /// Starts the draft's agent in the background, if it isn't already, so
    /// the next call doesn't wait for it to load the session. Runs when the
    /// popover opens and whenever a call takes the started agent.
    pub(super) fn prestart(&mut self, cx: &mut Context<Self>) {
        let Ok(launch) = self.launch(cx) else {
            return;
        };
        let slot = self.warm.clone();
        cx.background_executor()
            .spawn(async move {
                if let Err(err) = selection::prestart(&slot, launch, &std::env::temp_dir()) {
                    eprintln!("draftmux: starting the selection agent ahead: {err}");
                }
            })
            .detach();
    }

    /// Ends the started agent, which would wait for a call that won't come.
    pub(super) fn drop_warm(&mut self, cx: &mut Context<Self>) {
        let warm = self
            .warm
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(warm) = warm {
            // Waiting for it to exit blocks.
            cx.background_executor()
                .spawn(async move { drop(warm) })
                .detach();
        }
    }

    /// The call on the current draft's agent.
    fn launch(&self, cx: &App) -> Result<Launch, String> {
        let draft = self.draft.as_ref().ok_or("No draft is open.")?;
        let env = ShellEnv::global(cx).ok_or("Reading the login shell environment…")?;
        selection::launch::launch(draft, &env, &self.opencode)
    }

    /// Starts the draft's agent on `action` about `range` of `text` as the
    /// call `id`, which its previews and result reach the popover as (see
    /// [`Self::delivered`]) until it ends.
    pub(super) fn call(
        &mut self,
        id: RequestId,
        text: String,
        range: Range<usize>,
        action: SelectionAction,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let launch = self.launch(cx)?;
        let meta = &self.draft.as_ref().ok_or("No draft is open.")?.meta;
        // The count is an app preference, read on every call; the rest is
        // what the draft kept at creation.
        let alternatives = AppSettings::global(cx).read(cx).settings.alternatives();
        let request = Request::new(meta, text, range, action, alternatives);
        let warm = self
            .warm
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        // The next call, such as another action from the same popover or a
        // continuation, finds an agent ready instead of starting one.
        self.prestart(cx);

        let cancel = Arc::new(AtomicBool::new(false));
        let (send, updates) = async_channel::unbounded();
        let call = cx.background_executor().spawn({
            let cancel = cancel.clone();
            async move {
                selection::run(
                    launch,
                    &request,
                    &std::env::temp_dir(),
                    warm,
                    &cancel,
                    |options| {
                        let _ = send.try_send(options);
                    },
                )
            }
        });
        let task = cx.spawn(async move |this, cx| {
            while let Ok(options) = updates.recv().await {
                if this
                    .update(cx, |this, cx| {
                        this.delivered(id, Delivery::Preview(options), cx)
                    })
                    .is_err()
                {
                    return;
                }
            }
            let result = call.await;
            this.update(cx, |this, cx| {
                this.delivered(id, Delivery::Done(result), cx)
            })
            .ok();
        });
        self.calls.insert(id, Call::new(cancel, task));
        Ok(())
    }

    /// The call `id` has `delivery`: for the ghost if it streams into it,
    /// else for its request.
    pub(super) fn delivered(&mut self, id: RequestId, delivery: Delivery, cx: &mut Context<Self>) {
        let outcome = if self.state.is_ghost(id) {
            let first = |options: Vec<String>| options.into_iter().next().unwrap_or_default();
            match delivery {
                Delivery::Preview(options) => self.state.ghost_arrived(id, &first(options), false),
                Delivery::Done(Ok(options)) => self.state.ghost_arrived(id, &first(options), true),
                Delivery::Done(Err(err)) => self.state.ghost_failed(id, err),
            }
        } else {
            let panel_open = self.panel.is_some();
            match delivery {
                Delivery::Preview(options) => {
                    self.state.options_arrived(id, options, false, panel_open)
                }
                Delivery::Done(result) => self.state.request_done(id, result, panel_open),
            }
        };
        self.carry_out(outcome, cx);
    }
}
