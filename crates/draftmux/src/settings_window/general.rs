//! The General page: profiles, updates and other app-wide settings.

use super::*;

impl SettingsWindow {
    pub(super) fn general_page(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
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
    let spinner = || draftmux_ui::activity::spinner(c).into_any_element();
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
