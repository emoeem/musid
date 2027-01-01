//! Discovery and playback share the same version picker.
use crate::shell::shell::Shell;
use adw::prelude::*;
use gtk::glib;
use localization::tr;
use rufin_core::playback::{PlayRequest, QueuePlacement};
use std::rc::Rc;

pub(crate) fn button(
    shell: &Rc<Shell>,
    label: String,
    op: &'static str,
    uri: String,
) -> gtk::Button {
    let btn = gtk::Button::with_label(&label);
    btn.add_css_class("flat");
    let weak = Rc::downgrade(shell);
    btn.connect_clicked(move |_| {
        if let Some(shell) = weak.upgrade() {
            present(&shell, op, uri.clone());
        }
    });
    btn
}

fn note(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.)
        .wrap(true)
        .selectable(true)
        .build()
}

/// Why a pick is in the list.
fn why(reason: &str) -> String {
    match reason {
        "original" => tr("The original"),
        "cached" => tr("A download"),
        "favorite" => tr("A favorite"),
        "artist" => tr("Same artist"),
        "unplayed" => tr("Not played yet"),
        "mix" => tr("From your mix"),
        _ => tr("Another version"),
    }
}

/// Why the service that served a stream did.
fn because(reason: &str) -> String {
    match reason {
        "LX" => tr("Custom source script"),
        "original" => tr("The track's own service"),
        "preference" => tr("Your playback source"),
        _ => tr("Another service"),
    }
}

/// A service's last answer.
fn answered(state: &str) -> String {
    match state {
        "ok" => tr("Answered"),
        "error" => tr("Failed"),
        "timeout" => tr("Timed out"),
        "unreachable" => tr("Unreachable"),
        "preview" => tr("Preview clip"),
        "resolve_error" => tr("Could not resolve"),
        _ => tr("Unknown"),
    }
}

fn choose(shell: &Rc<Shell>, uri: String, kind: &'static str, choice: String) {
    let source = shell.products.source.clone();
    let shell = Rc::downgrade(shell);
    glib::spawn_future_local(async move {
        let result = source.musid_choose(uri, kind.into(), choice).await;
        if let Some(shell) = shell.upgrade() {
            let text = result.map_or_else(|e| e.to_string(), |_| tr("Saved"));
            shell.control_feedback.show_feedback_toast(text);
        }
    });
}

fn present(shell: &Rc<Shell>, op: &'static str, uri: String) {
    let source = shell.products.source.clone();
    let dialog = adw::Dialog::builder()
        .title(match op {
            "daily" => tr("Daily mix"),
            "favorites" => tr("Favorites"),
            "status" => tr("Music services"),
            "radio" => tr("Track radio"),
            "retry" => tr("Retry failed services"),
            _ => tr("Versions"),
        })
        .content_width(600)
        .content_height(590)
        .build();
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    let list = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_start(18)
        .margin_end(18)
        .margin_top(12)
        .margin_bottom(18)
        .build();
    view.set_content(Some(
        &gtk::ScrolledWindow::builder()
            .child(&list)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build(),
    ));
    dialog.set_child(Some(&view));
    dialog.present(Some(&shell.chrome.window));
    if op == "status" {
        let failures = source.musid_search_failures();
        if let Some((state, providers)) = failures.split_first() {
            let text = if state == "all" {
                tr("All services failed")
            } else {
                tr("Some services failed")
            };
            let names = providers
                .iter()
                .map(|name| tr(name))
                .collect::<Vec<_>>()
                .join(", ");
            list.append(&note(&format!("{} · {}", text, names)));
            list.append(&button(
                shell,
                tr("Retry failed services"),
                "retry",
                String::new(),
            ));
        }
        let mut policies = vec![
            (String::new(), tr("Automatic")),
            ("local".into(), tr("Prefer local files")),
            ("cached".into(), tr("Prefer downloads")),
            ("lossless".into(), tr("Prefer lossless")),
            ("album".into(), tr("Keep album source")),
        ];
        let providers = source.musid_discovery_providers();
        policies.extend(providers.iter().map(|p| (p.id.clone(), tr(&p.name))));
        let labels = policies
            .iter()
            .map(|(_, label)| label.as_str())
            .collect::<Vec<_>>();
        let combo = adw::ComboRow::builder()
            .title(tr("Playback source"))
            .model(&gtk::StringList::new(&labels))
            .build();
        let current = source.musid_policy();
        combo.set_selected(
            policies
                .iter()
                .position(|(id, _)| *id == current)
                .unwrap_or_default() as u32,
        );
        let weak = Rc::downgrade(shell);
        combo.connect_selected_notify(move |row| {
            if let Some(shell) = weak.upgrade()
                && let Some((id, _)) = policies.get(row.selected() as usize)
            {
                choose(&shell, String::new(), "policy", id.clone());
            }
        });
        let group = adw::PreferencesGroup::new();
        group.add(&combo);
        for provider in providers {
            let health = source.musid_provider_health(provider.id);
            group.add(
                &adw::ActionRow::builder()
                    .title(tr(&provider.name))
                    .subtitle(format!("{} · {} ms", answered(&health.state), health.ms))
                    .build(),
            );
        }
        list.append(&group);
        return;
    }
    let versions = matches!(op, "versions" | "match");
    if versions {
        if let Some(r) = source.musid_resolution(uri.clone()) {
            list.append(&note(&format!(
                "{} · {} → {} · {} · {}{}",
                tr(&r.service),
                r.requested,
                r.quality,
                r.format,
                because(&r.reason),
                if r.preview {
                    format!(" · {}", tr("Preview clip"))
                } else if !r.duration_known {
                    format!(" · {}", tr("Unknown duration"))
                } else {
                    String::new()
                }
            )));
        }
        let tools = adw::WrapBox::new();
        for (title, method) in [
            (tr("Find matches"), "match"),
            (tr("Track radio"), "radio"),
            (tr("Music services"), "status"),
        ] {
            tools.append(&button(shell, title, method, uri.clone()));
        }
        list.append(&tools);
        list.append(&note(&tr("Pins apply the next time this track plays.")));
    }
    let status = note(&tr("Loading..."));
    list.append(&status);
    let weak = Rc::downgrade(shell);
    let list = list.downgrade();
    glib::spawn_future_local(async move {
        let result = source.musid_picks(op.into(), uri.clone()).await;
        let (Some(list), Some(shell)) = (list.upgrade(), weak.upgrade()) else {
            return;
        };
        let rows = match result {
            Ok(rows) if !rows.is_empty() => rows,
            Ok(_) => {
                status.set_label(&tr("No results"));
                return;
            }
            Err(e) => {
                status.set_label(&e.to_string());
                return;
            }
        };
        status.set_visible(false);
        if !versions {
            let all = gtk::Button::with_label(&tr("Play All"));
            let uris = rows.iter().map(|r| r.uri.clone()).collect::<Vec<_>>();
            let playback = shell.products.playback.clone();
            all.connect_clicked(move |_| {
                playback.play_selection(PlayRequest::uris(
                    uris.clone(),
                    QueuePlacement::Replace { anchor_index: 0 },
                ));
            });
            list.append(&all);
        }
        for item in rows {
            let title = note(&item.title);
            title.add_css_class("heading");
            list.append(&title);
            list.append(&note(&format!(
                "{} · {} · {} · {} · {}:{:02} · {}",
                item.artist,
                item.album,
                item.source,
                item.format,
                item.seconds / 60,
                item.seconds % 60,
                why(&item.reason)
            )));
            let actions = adw::WrapBox::new();
            let play = gtk::Button::with_label(&tr("Play"));
            let playback = shell.products.playback.clone();
            let media = item.uri.clone();
            play.connect_clicked(move |_| {
                playback.play_selection(PlayRequest::uris(
                    vec![media.clone()],
                    QueuePlacement::Replace { anchor_index: 0 },
                ));
            });
            actions.append(&play);
            if versions {
                for (kind, pinned, label) in [
                    (
                        "version",
                        item.pinned,
                        if item.pinned {
                            tr("Unpin")
                        } else {
                            tr("Pin version")
                        },
                    ),
                    (
                        "lyrics",
                        item.lyrics_pinned,
                        if item.lyrics_pinned {
                            tr("Unpin lyrics")
                        } else {
                            tr("Pin lyrics")
                        },
                    ),
                ] {
                    if kind == "lyrics" && !item.lyrics {
                        continue;
                    }
                    let pin = gtk::Button::with_label(&label);
                    let key = uri.clone();
                    let id = if pinned {
                        String::new()
                    } else {
                        item.uri.clone()
                    };
                    let shell = weak.clone();
                    pin.connect_clicked(move |btn| {
                        if let Some(shell) = shell.upgrade() {
                            choose(&shell, key.clone(), kind, id.clone());
                            if let Some(parent) = btn
                                .ancestor(adw::Dialog::static_type())
                                .and_downcast::<adw::Dialog>()
                            {
                                parent.close();
                            }
                        }
                    });
                    actions.append(&pin);
                }
            } else {
                actions.append(&button(&shell, tr("Versions"), "versions", item.uri));
            }
            list.append(&actions);
            list.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        }
    });
}
