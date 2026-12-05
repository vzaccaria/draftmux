//! opencode's models for the Settings window: listed by an opencode 2
//! server of their own, in the home folder, the first time a window asks,
//! and kept while the app runs.

use std::collections::HashMap;
use std::time::Duration;

use draftmux_chat_ui::model_picker::ModelList;
use draftmux_pi_profiles::ModelRef;
use gpui::{App, AppContext as _, Context, Entity, Global, Task};
use shell_env::ShellEnv;

/// How long each of the listing server's requests may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub struct OpencodeCatalog {
    pub models: ModelList,
    /// The variants of each listed model, in opencode's order.
    variants: HashMap<ModelRef, Vec<String>>,
    _load: Option<Task<()>>,
}

struct GlobalOpencodeCatalog(Entity<OpencodeCatalog>);

impl Global for GlobalOpencodeCatalog {}

impl OpencodeCatalog {
    /// The catalog, which starts listing the first time it's asked for.
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(catalog) = Self::existing(cx) {
            return catalog;
        }
        let catalog = cx.new(|cx| {
            let mut catalog = Self {
                models: ModelList::Loading,
                variants: HashMap::new(),
                _load: None,
            };
            catalog.reload(cx);
            catalog
        });
        cx.set_global(GlobalOpencodeCatalog(catalog.clone()));
        catalog
    }

    /// The catalog, when something asked for it before.
    pub fn existing(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalOpencodeCatalog>()
            .map(|catalog| catalog.0.clone())
    }

    /// The variants of `model`; none when it isn't listed.
    pub fn variants(&self, model: &ModelRef) -> &[String] {
        self.variants.get(model).map_or(&[], Vec::as_slice)
    }

    /// Lists the models again. Without opencode 2 the list fails with the
    /// message saying so.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.models = ModelList::Loading;
        cx.notify();
        self._load = Some(cx.spawn(async move |this, cx| {
            let env = cx.update(|cx| ShellEnv::ready(cx)).await;
            let listed = cx
                .background_spawn(async move {
                    let program = crate::opencode::program(env.vars())?;
                    let home =
                        std::env::home_dir().ok_or("There's no home folder to run opencode in.")?;
                    let command =
                        crate::opencode::command_factory(program, env.vars().to_vec(), home);
                    draftmux_opencode_rpc::models(&command, REQUEST_TIMEOUT)
                        .map_err(|err| format!("Couldn't list opencode's models: {err}"))
                })
                .await;
            this.update(cx, |this, cx| {
                match listed {
                    Ok(listed) => {
                        this.variants = listed
                            .iter()
                            .map(|model| {
                                (
                                    ModelRef::new(&model.provider, &model.id),
                                    model.variants.clone(),
                                )
                            })
                            .collect();
                        let models: Vec<ModelRef> = listed
                            .into_iter()
                            .map(|model| ModelRef::new(model.provider, model.id))
                            .collect();
                        this.models = ModelList::Loaded(models.into());
                    }
                    Err(err) => this.models = ModelList::Failed(err.into()),
                }
                cx.notify();
            })
            .ok();
        }));
    }
}
