use super::*;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use gtk::{gdk, gio, glib};
use localization::{track_count_text, trn_with};
use sources::{
    MusidLoginState, MusidLxScriptInfo, MusidLxState, MusidProviderInfo, MusidProviderStatus,
    MusidQrPoll, MusidQrPollState, MusidSettingsInput, MusidSyncCollection, MusidSyncDirection,
    MusidSyncOptions, MusidSyncPlan, MusidSyncPolicy, MusidSyncProgress, MusidSyncReport,
    MusidSyncTarget,
};

struct MusidSetupFlow {
    presentation: &'static SourcePresentation,
    name: Rc<RefCell<String>>,
    disabled: Rc<RefCell<HashSet<String>>>,
}

pub(super) fn setup_flow(
    _shell: &Rc<Shell>,
    presentation: &'static SourcePresentation,
) -> Rc<dyn SourceSetupFlow> {
    Rc::new(MusidSetupFlow {
        presentation,
        name: Rc::new(RefCell::new(presentation.title())),
        disabled: Rc::new(RefCell::new(HashSet::new())),
    })
}

impl SourceSetupFlow for MusidSetupFlow {
    fn view(&self, shell: &Rc<Shell>, context: &SetupViewContext) -> gtk::Widget {
        let (scroller, content, actions, status) =
            setup_scaffold(shell, self.presentation.icon(), &self.presentation.title());

        let general = adw::PreferencesGroup::builder()
            .title(self.presentation.title())
            .description(tr(
                "Aggregated streaming search, daily charts, lyrics, and share-link import",
            ))
            .build();
        let name_row = adw::EntryRow::builder()
            .title(tr("Name"))
            .text(self.name.borrow().as_str())
            .build();
        let draft = Rc::clone(&self.name);
        name_row.connect_text_notify(move |row| *draft.borrow_mut() = row.text().to_string());
        general.add(&name_row);
        content.append(&general);

        let services_group = build_services_group(&shell.products.source, &self.disabled);
        content.append(&services_group);

        let lx_group = build_lx_sources_group(shell, None);
        content.append(&lx_group);

        let accounts_group = build_accounts_group(shell);
        content.append(&accounts_group);

        let connect = text_button("rufin-network-server-symbolic", "Connect");
        connect.add_css_class("suggested-action");
        connect_entry_row_activation(&name_row, &connect);
        source_enter_controller(&connect);
        *context.actions.borrow_mut() = Some(SetupActions {
            status: status.clone(),
            connect: connect.clone(),
            ready: Rc::new(|| true),
        });

        let source = shell.products.source.clone();
        let disabled = Rc::clone(&self.disabled);
        let name = Rc::clone(&self.name);
        let status_for_connect = status.clone();
        connect.connect_clicked(move |button| {
            let mut disabled_providers: Vec<String> = disabled.borrow().iter().cloned().collect();
            disabled_providers.sort();
            let all_count = source.musid_providers().len();
            if all_count > 0 && disabled_providers.len() >= all_count {
                status_for_connect.set_text(&tr("Enable at least one music service"));
                status_for_connect.add_css_class("error-text");
                status_for_connect.set_visible(true);
                return;
            }
            begin_connect_attempt(&status_for_connect, button, &tr("Preparing library..."));
            let name = name.borrow().trim().to_string();
            source.configure_source(SourceSetup::Musid {
                name: Some(name).filter(|s| !s.is_empty()),
                settings: MusidSettingsInput { disabled_providers },
            });
        });

        actions.append(&connect);
        content.append(&actions);
        content.append(&status);
        scroller.upcast()
    }
}

pub(super) fn settings_group(
    shell: &Rc<Shell>,
    saved: &EditableSource,
    _presentation: &'static SourcePresentation,
) -> Result<gtk::Widget, String> {
    let section = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .build();

    let initial_disabled: HashSet<String> = saved
        .musid_settings
        .as_ref()
        .map(|s| s.disabled_providers.iter().cloned().collect())
        .unwrap_or_default();
    let disabled = Rc::new(RefCell::new(initial_disabled));

    let general = adw::PreferencesGroup::builder()
        .title(tr("Source Settings"))
        .build();
    let name_row = adw::EntryRow::builder()
        .title(tr("Name"))
        .text(&saved.source.name)
        .build();
    general.add(&name_row);
    section.append(&general);

    let services_group = build_services_group(&shell.products.source, &disabled);
    section.append(&services_group);

    let lx_group = build_lx_sources_group(shell, None);
    section.append(&lx_group);

    let accounts_group = build_accounts_group(shell);
    section.append(&accounts_group);

    let save = gtk::Button::builder()
        .label(tr("Save"))
        .halign(gtk::Align::End)
        .build();
    save.add_css_class("suggested-action");
    connect_entry_row_activation(&name_row, &save);

    let source = shell.products.source.clone();
    let source_id = saved.source.id.clone();
    let weak_shell = Rc::downgrade(shell);
    save.connect_clicked(move |button| {
        let mut disabled_providers: Vec<String> = disabled.borrow().iter().cloned().collect();
        disabled_providers.sort();
        let all_count = source.musid_providers().len();
        if all_count > 0 && disabled_providers.len() >= all_count {
            if let Some(shell) = weak_shell.upgrade() {
                shell
                    .control_feedback
                    .show_feedback_toast(tr("Enable at least one music service"));
            }
            return;
        }
        let source = source.clone();
        let source_id = source_id.clone();
        let name = name_row.text().trim().to_string();
        let settings = MusidSettingsInput { disabled_providers };
        if let Some(shell) = weak_shell.upgrade() {
            complete_source_save(&shell, button, async move {
                source
                    .save_musid(Some(source_id), name, settings)
                    .await
                    .map_err(|error| error.to_string())
            });
        }
    });

    section.append(&save);
    Ok(section.upcast())
}

fn build_services_group(
    source: &SourceHandle,
    disabled: &Rc<RefCell<HashSet<String>>>,
) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title(tr("Music Services"))
        .description(tr(
            "Choose which platforms participate in aggregated search, charts, and link resolution",
        ))
        .build();
    for info in source.musid_providers() {
        let subtitle = if info.supports_charts {
            tr("Search, playback, and daily charts")
        } else {
            tr("Search and playback")
        };
        let is_enabled = !disabled.borrow().contains(&info.id);
        let row = adw::SwitchRow::builder()
            .title(tr(&info.name))
            .subtitle(subtitle)
            .active(is_enabled)
            .build();
        let disabled = Rc::clone(disabled);
        let provider_id = info.id.clone();
        row.connect_active_notify(move |switch| {
            let mut set = disabled.borrow_mut();
            if switch.is_active() {
                set.remove(&provider_id);
            } else {
                set.insert(provider_id.clone());
            }
        });
        group.add(&row);
    }
    group
}

/// One provider's account row with its Sign Out. The row's buttons run the group's refresh,
/// which holds these rows, so the widgets are held weakly or the two would keep each other.
struct AccountRowWidgets {
    info: MusidProviderInfo,
    row: glib::WeakRef<adw::ActionRow>,
    logout_btn: glib::WeakRef<gtk::Button>,
}

fn build_accounts_group(shell: &Rc<Shell>) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title(tr("Service Accounts"))
        .description(tr(
            "Sign in via QR code or browser cookies to unlock full-track and high-bitrate streams",
        ))
        .build();

    let rows: Rc<RefCell<Vec<AccountRowWidgets>>> = Rc::new(RefCell::new(Vec::new()));

    // Syncing goes between two signed-in services, so it is offered once two are.
    let sync_row = adw::ActionRow::builder()
        .title(tr("Sync Playlists"))
        .subtitle(tr(
            "Copy playlists and liked songs between two signed-in services",
        ))
        .visible(false)
        .build();
    let sync_btn = gtk::Button::builder()
        .label(tr("Sync..."))
        .valign(gtk::Align::Center)
        .build();
    sync_btn.add_css_class("suggested-action");
    {
        let weak_shell = Rc::downgrade(shell);
        sync_btn.connect_clicked(move |_| {
            if let Some(shell) = weak_shell.upgrade() {
                present_sync_dialog(&shell);
            }
        });
    }
    sync_row.add_suffix(&sync_btn);
    group.add(&sync_row);
    let sync_row: glib::WeakRef<adw::ActionRow> = sync_row.downgrade();

    let refresh: Rc<dyn Fn()> = {
        let source = shell.products.source.clone();
        let rows_ref = Rc::clone(&rows);
        let sync_row = sync_row.clone();
        Rc::new(move || {
            let source = source.clone();
            let rows_ref = Rc::clone(&rows_ref);
            let sync_row = sync_row.clone();
            glib::spawn_future_local(async move {
                let statuses = source.musid_provider_statuses().await;
                let services = source.musid_sync_providers().await.unwrap_or_default();
                if let Some(row) = sync_row.upgrade() {
                    row.set_visible(services.len() >= 2);
                }
                let items = rows_ref.borrow();
                for widget in items.iter() {
                    if let Some(status) = statuses
                        .iter()
                        .find(|status| status.info.id == widget.info.id)
                    {
                        apply_account_status(widget, status);
                    }
                }
            });
        })
    };

    for info in shell
        .products
        .source
        .musid_providers()
        .into_iter()
        .filter(|p| p.supports_qr_login || p.supports_cookie_login)
    {
        let row = adw::ActionRow::builder()
            .title(tr(&info.name))
            .subtitle(tr("Checking session..."))
            .build();
        let actions = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .valign(gtk::Align::Center)
            .build();

        if info.supports_qr_login {
            let qr_btn = gtk::Button::builder()
                .label(tr("QR Login"))
                .valign(gtk::Align::Center)
                .build();
            let weak_shell = Rc::downgrade(shell);
            let provider = info.clone();
            let on_done = Rc::clone(&refresh);
            qr_btn.connect_clicked(move |_| {
                if let Some(shell) = weak_shell.upgrade() {
                    present_qr_login_dialog(&shell, &provider, false, Rc::clone(&on_done));
                }
            });
            actions.append(&qr_btn);
        }

        if info.supports_wechat_qr_login {
            let wx_btn = gtk::Button::builder()
                .label(tr("WeChat QR"))
                .valign(gtk::Align::Center)
                .build();
            let weak_shell = Rc::downgrade(shell);
            let provider = info.clone();
            let on_done = Rc::clone(&refresh);
            wx_btn.connect_clicked(move |_| {
                if let Some(shell) = weak_shell.upgrade() {
                    present_qr_login_dialog(&shell, &provider, true, Rc::clone(&on_done));
                }
            });
            actions.append(&wx_btn);
        }

        if info.supports_cookie_login {
            let cookie_btn = gtk::Button::builder()
                .label(tr("Cookies"))
                .valign(gtk::Align::Center)
                .build();
            let weak_shell = Rc::downgrade(shell);
            let provider = info.clone();
            let on_done = Rc::clone(&refresh);
            cookie_btn.connect_clicked(move |_| {
                if let Some(shell) = weak_shell.upgrade() {
                    present_cookie_dialog(&shell, &provider, Rc::clone(&on_done));
                }
            });
            actions.append(&cookie_btn);
        }

        let logout_btn = gtk::Button::builder()
            .label(tr("Sign Out"))
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        logout_btn.add_css_class("destructive-action");
        {
            let source = shell.products.source.clone();
            let weak_shell = Rc::downgrade(shell);
            let provider_id = info.id.clone();
            let on_done = Rc::clone(&refresh);
            logout_btn.connect_clicked(move |btn| {
                btn.set_sensitive(false);
                let source = source.clone();
                let weak_shell = weak_shell.clone();
                let provider_id = provider_id.clone();
                let on_done = Rc::clone(&on_done);
                let btn_ref = btn.clone();
                glib::spawn_future_local(async move {
                    if let Err(error) = source.musid_logout(provider_id).await
                        && let Some(shell) = weak_shell.upgrade()
                    {
                        shell
                            .control_feedback
                            .show_feedback_toast(error.to_string());
                    }
                    btn_ref.set_sensitive(true);
                    on_done();
                });
            });
        }
        actions.append(&logout_btn);
        row.add_suffix(&actions);
        group.add(&row);
        rows.borrow_mut().push(AccountRowWidgets {
            info,
            row: row.downgrade(),
            logout_btn: logout_btn.downgrade(),
        });
    }

    refresh();
    group
}

fn apply_account_status(widget: &AccountRowWidgets, status: &MusidProviderStatus) {
    let (Some(row), Some(logout_btn)) = (widget.row.upgrade(), widget.logout_btn.upgrade()) else {
        return;
    };
    match &status.login {
        MusidLoginState::LoggedOut => {
            row.set_subtitle(&tr("Signed out"));
            logout_btn.set_visible(false);
        }
        MusidLoginState::LoggedIn {
            user_id,
            display_name,
        } => {
            let label = display_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| user_id.as_deref().filter(|s| !s.is_empty()))
                .map_or_else(
                    || tr("Signed in"),
                    |who| format!("{}: {who}", tr("Signed in")),
                );
            row.set_subtitle(&label);
            logout_btn.set_visible(true);
        }
        MusidLoginState::Expired => {
            row.set_subtitle(&tr("Session expired"));
            logout_btn.set_visible(true);
        }
    }
}

/// Where reading a service's collections stands.
#[derive(Clone)]
enum SyncRead {
    /// Being read, which nothing can show yet.
    Reading,
    /// Could not be read, until the dialog is opened again.
    Failed,
    Read(Vec<MusidSyncCollection>),
}

/// Which of the target account's playlists a sync writes into.
#[derive(Clone, PartialEq)]
enum SyncTo {
    /// The first one the account has, or a new playlist when it has none.
    First,
    /// A playlist the sync creates.
    New,
    /// One the account has, by its id.
    Playlist(String),
}

/// What a sync is set up to do while its dialog is open.
struct SyncDraft {
    providers: Vec<MusidProviderInfo>,
    /// Each service's collections, as far as they were read.
    collections: HashMap<String, SyncRead>,
    from_provider: String,
    from_collection: Option<String>,
    to_provider: String,
    to: SyncTo,
    new_name: String,
    options: MusidSyncOptions,
    /// What the last preview found, which the sync does.
    plans: Vec<MusidSyncPlan>,
}

impl SyncDraft {
    /// A service's collections, once they were read.
    fn collections_of(&self, provider_id: &str) -> Option<&[MusidSyncCollection]> {
        match self.collections.get(provider_id)? {
            SyncRead::Read(collections) => Some(collections),
            _ => None,
        }
    }

    fn collection(&self, provider_id: &str, id: &str) -> Option<MusidSyncCollection> {
        self.collections_of(provider_id)?
            .iter()
            .find(|collection| collection.id == id)
            .cloned()
    }

    /// Where reading a service's collections stands, which starts reading them when nobody has
    /// yet: the service is added to `reading` then.
    fn read_collections(&mut self, provider_id: &str, reading: &mut Vec<String>) -> SyncRead {
        match self.collections.entry(provider_id.to_owned()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.get().clone(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(SyncRead::Reading);
                reading.push(provider_id.to_owned());
                SyncRead::Reading
            }
        }
    }

    /// The id of the playlist chosen as the target, once its service's collections were read.
    fn to_id(&self) -> Option<&str> {
        match &self.to {
            SyncTo::Playlist(id) => Some(id.as_str()),
            SyncTo::First => self
                .collections_of(&self.to_provider)?
                .first()
                .map(|collection| collection.id.as_str()),
            SyncTo::New => None,
        }
    }

    /// What the dialog has chosen, once every part of it was read.
    fn selection(&self) -> Option<(MusidSyncCollection, MusidSyncTarget)> {
        let source = self.collection(&self.from_provider, self.from_collection.as_deref()?)?;
        let target = if self.to == SyncTo::New {
            let name = self.new_name.trim();
            (!name.is_empty()).then_some(MusidSyncTarget::NewPlaylist {
                provider_id: self.to_provider.clone(),
                name: name.to_owned(),
            })?
        } else {
            MusidSyncTarget::Existing {
                collection: self.collection(&self.to_provider, self.to_id()?)?,
            }
        };
        Some((source, target))
    }
}

/// The widgets of the sync dialog. Its rows reach the other rows through a weak reference to
/// this, or the widgets would keep each other.
struct SyncWidgets {
    choices: adw::PreferencesGroup,
    how: adw::PreferencesGroup,
    from_service: adw::ComboRow,
    from_collection: adw::ComboRow,
    to_service: adw::ComboRow,
    to_collection: adw::ComboRow,
    new_name: adw::EntryRow,
    direction: adw::ComboRow,
    policy: adw::ComboRow,
    preview: gtk::Label,
    preview_btn: gtk::Button,
    sync_btn: gtk::Button,
    stop_btn: gtk::Button,
    spinner: gtk::Spinner,
}

/// Lists `titles` in `row` and selects the one at `selected`.
fn sync_combo(row: &adw::ComboRow, titles: &[String], selected: usize) {
    let titles: Vec<&str> = titles.iter().map(String::as_str).collect();
    row.set_model(Some(&gtk::StringList::new(&titles)));
    row.set_selected(selected.min(titles.len().saturating_sub(1)) as u32);
}

/// A collection as the dialog lists it.
fn sync_collection_title(collection: &MusidSyncCollection) -> String {
    format!(
        "{} · {}",
        collection.name,
        track_count_text(u64::from(collection.track_count))
    )
}

/// Lists `lead` and then the service's collections in `row`, the one `select` picks among them
/// chosen when there are any, else the first, or `lead`. Says which collection is chosen: none
/// while they are being read, when they could not be or when `lead` is.
fn sync_collections_combo(
    row: &adw::ComboRow,
    read: SyncRead,
    lead: Option<String>,
    select: impl FnOnce(&[MusidSyncCollection]) -> Option<usize>,
) -> Option<MusidSyncCollection> {
    let collections = match read {
        SyncRead::Read(collections) => collections,
        SyncRead::Reading => {
            sync_combo(row, &[tr("Reading the playlists...")], 0);
            row.set_sensitive(false);
            return None;
        }
        SyncRead::Failed => {
            sync_combo(row, &[tr("Could not read this account's playlists")], 0);
            row.set_sensitive(false);
            return None;
        }
    };
    row.set_sensitive(!collections.is_empty());
    if collections.is_empty() && lead.is_none() {
        sync_combo(row, &[tr("This account has no playlists")], 0);
        return None;
    }
    let chosen = select(&collections).unwrap_or(0);
    let has_lead = lead.is_some();
    let titles: Vec<String> = lead
        .into_iter()
        .chain(collections.iter().map(sync_collection_title))
        .collect();
    sync_combo(row, &titles, if has_lead { chosen + 1 } else { chosen });
    collections.get(chosen).cloned()
}

/// `count` of a sync's songs, as one line of its preview or report says it.
fn sync_count(singular: &str, plural: &str, count: u32) -> String {
    trn_with(
        singular,
        plural,
        u64::from(count),
        &[("count", &count.to_string())],
    )
}

/// The collection a plan writes into, as the preview names it.
fn sync_target_title(target: &MusidSyncTarget) -> String {
    match target {
        MusidSyncTarget::Existing { collection } => collection.name.clone(),
        MusidSyncTarget::NewPlaylist { name, .. } => {
            tr_with("{name} (a new playlist)", &[("name", name)])
        }
    }
}

/// What one plan would do, as the preview shows it.
fn sync_plan_text(plan: &MusidSyncPlan) -> String {
    let mut text = format!(
        "{} → {}: {}",
        plan.source.name,
        sync_target_title(&plan.target),
        [
            sync_count(
                "{count} song to add",
                "{count} songs to add",
                plan.additions
            ),
            sync_count(
                "{count} song already there",
                "{count} songs already there",
                plan.already_present,
            ),
            sync_count(
                "{count} song to remove",
                "{count} songs to remove",
                plan.removals,
            ),
        ]
        .join(" · ")
    );
    for (mark, songs) in [
        ("+", &plan.to_add),
        ("−", &plan.to_remove),
        ("⚠", &plan.conflicts),
    ] {
        for song in songs {
            text.push_str(&format!("\n{mark} {song}"));
        }
    }
    text
}

/// What one sync did, as the dialog shows it.
fn sync_report_text(report: &MusidSyncReport) -> String {
    let mut lines = vec![if report.cancelled {
        tr_with(
            "Stopped before the end, in {target}:",
            &[("target", &report.target_name)],
        )
    } else {
        tr_with("In {target}:", &[("target", &report.target_name)])
    }];
    lines.push(sync_count(
        "{count} song added",
        "{count} songs added",
        report.added,
    ));
    lines.push(sync_count(
        "{count} song was already there",
        "{count} songs were already there",
        report.already_present,
    ));
    lines.push(sync_count(
        "{count} song removed",
        "{count} songs removed",
        report.removed,
    ));
    if report.unconfirmed > 0 {
        lines.push(sync_count(
            "{count} change could not be confirmed",
            "{count} changes could not be confirmed",
            report.unconfirmed,
        ));
    }
    if let Some(error) = &report.error {
        lines.push(error.clone());
    }
    lines.extend(report.failed.iter().map(|failed| {
        format!(
            "{} · {}: {}",
            failed.title,
            failed.artist,
            tr(&failed.reason)
        )
    }));
    lines.join("\n")
}

/// Where the running sync is, as its dialog shows it.
fn sync_progress_text(progress: &MusidSyncProgress) -> String {
    let count = |count: u32| count.to_string();
    if progress.to_write > 0 {
        tr_with(
            "Writing {done} of {total} songs",
            &[
                ("done", &count(progress.written)),
                ("total", &count(progress.to_write)),
            ],
        )
    } else if progress.to_place > 0 {
        tr_with(
            "Finding a match for {done} of {total} songs",
            &[
                ("done", &count(progress.placed)),
                ("total", &count(progress.to_place)),
            ],
        )
    } else {
        tr("Reading the collections...")
    }
}

/// What the dialog says until there is a preview or a report.
fn sync_hint() -> String {
    tr("Choose what to sync, then Preview tells what it would do.")
}

/// Shows `text` where the dialog says what it found or did, as an error when `failed` is set.
fn sync_show_preview(preview: &gtk::Label, text: &str, failed: bool) {
    preview.set_text(text);
    if failed {
        preview.add_css_class("error-text");
    } else {
        preview.remove_css_class("error-text");
    }
}

/// Shows the dialog of a sync that runs, or of one that waits for its choices again.
fn sync_running(widgets: &SyncWidgets, running: bool) {
    widgets.choices.set_sensitive(!running);
    widgets.how.set_sensitive(!running);
    widgets.preview_btn.set_sensitive(!running);
    widgets.sync_btn.set_visible(!running);
    widgets.sync_btn.set_sensitive(false);
    widgets.stop_btn.set_visible(running);
    widgets.spinner.set_visible(running);
}

/// Opens the sync dialog, once it knows which services can be synced between.
fn present_sync_dialog(shell: &Rc<Shell>) {
    let source = shell.products.source.clone();
    let weak_shell = Rc::downgrade(shell);
    glib::spawn_future_local(async move {
        let providers = source.musid_sync_providers().await.unwrap_or_default();
        let Some(shell) = weak_shell.upgrade() else {
            return;
        };
        // A sync goes from one service to another, so it needs two signed-in accounts.
        if providers.len() < 2 {
            shell
                .control_feedback
                .show_feedback_toast(tr("Sign in to two services to sync between them"));
            return;
        }
        show_sync_dialog(&shell, providers);
    });
}

/// The dialog that syncs a playlist, or the liked songs, from one signed-in service into
/// another: what goes where and how, a preview of it, and then the sync, which can be stopped.
fn show_sync_dialog(shell: &Rc<Shell>, providers: Vec<MusidProviderInfo>) {
    let dialog = adw::Dialog::builder().title(tr("Sync Playlists")).build();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());

    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(16)
        .margin_bottom(20)
        .margin_start(20)
        .margin_end(20)
        .build();

    let choices = adw::PreferencesGroup::builder().build();
    let from_service = adw::ComboRow::builder().title(tr("From")).build();
    let from_collection = adw::ComboRow::builder().title(tr("Playlist")).build();
    let to_service = adw::ComboRow::builder().title(tr("To")).build();
    let to_collection = adw::ComboRow::builder().title(tr("Into")).build();
    let new_name = adw::EntryRow::builder()
        .title(tr("New playlist name"))
        .visible(false)
        .build();
    choices.add(&from_service);
    choices.add(&from_collection);
    choices.add(&to_service);
    choices.add(&to_collection);
    choices.add(&new_name);
    body.append(&choices);

    let how = adw::PreferencesGroup::builder().build();
    let direction = adw::ComboRow::builder().title(tr("Direction")).build();
    let policy = adw::ComboRow::builder()
        .title(tr("Songs the target has beyond the source"))
        .build();
    how.add(&direction);
    how.add(&policy);
    body.append(&how);

    // What the dialog says: how to start, then what the preview found, where a sync is while it
    // runs and what it did. Always as tall, so the dialog keeps its size while one replaces the
    // other, and a long report scrolls in it.
    let said = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();
    let spinner = gtk::Spinner::builder()
        .spinning(true)
        .valign(gtk::Align::Start)
        .visible(false)
        .build();
    let preview = gtk::Label::builder()
        .label(sync_hint())
        .xalign(0.0)
        .wrap(true)
        .selectable(true)
        .hexpand(true)
        .valign(gtk::Align::Start)
        .build();
    said.append(&spinner);
    said.append(&preview);
    let said_window = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .min_content_height(120)
        .max_content_height(120)
        .build();
    said_window.set_child(Some(&said));
    body.append(&said_window);

    let actions = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .halign(gtk::Align::End)
        .build();
    let stop_btn = gtk::Button::builder()
        .label(tr("Stop"))
        .visible(false)
        .build();
    let preview_btn = gtk::Button::builder().label(tr("Preview")).build();
    let sync_btn = gtk::Button::builder()
        .label(tr("Sync"))
        .sensitive(false)
        .build();
    sync_btn.add_css_class("suggested-action");
    actions.append(&stop_btn);
    actions.append(&preview_btn);
    actions.append(&sync_btn);
    body.append(&actions);
    let repeat = adw::WrapBox::builder()
        .child_spacing(6)
        .line_spacing(6)
        .build();
    let interval =
        gtk::DropDown::from_strings(&[&tr("Daily"), &tr("Weekly"), &tr("Every 30 days")]);
    let schedule = gtk::Button::with_label(&tr("Schedule additions"));
    let stop_schedule = gtk::Button::with_label(&tr("Stop schedule"));
    let history = gtk::Button::with_label(&tr("Sync history"));
    repeat.append(&interval);
    for btn in [&schedule, &stop_schedule, &history] {
        btn.add_css_class("flat");
        repeat.append(btn);
    }
    body.append(&repeat);

    // On a window shorter than the form, the rest of it scrolls.
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .build();
    scroller.set_child(Some(&body));
    toolbar.set_content(Some(&scroller));
    dialog.set_child(Some(&toolbar));

    let draft = Rc::new(RefCell::new(SyncDraft {
        from_provider: providers[0].id.clone(),
        to_provider: providers[1].id.clone(),
        providers,
        collections: HashMap::new(),
        from_collection: None,
        to: SyncTo::First,
        new_name: String::new(),
        options: MusidSyncOptions::default(),
        plans: Vec::new(),
    }));
    let widgets = Rc::new(SyncWidgets {
        choices,
        how,
        from_service,
        from_collection,
        to_service,
        to_collection,
        new_name,
        direction,
        policy,
        preview,
        preview_btn,
        sync_btn,
        stop_btn,
        spinner,
    });
    let weak_widgets = Rc::downgrade(&widgets);
    let source = shell.products.source.clone();
    let weak_shell = Rc::downgrade(shell);
    // Whether the rows are being set from the draft, and not by their owner.
    let updating = Rc::new(Cell::new(false));
    let running = Rc::new(Cell::new(false));

    // The rows' handlers reach the other rows through a weak reference to their widgets, which
    // would keep each other alive for ever when held strongly: the dialog's own handler holds
    // them instead, and lets go as the dialog closes. A sync nobody watches any more is stopped:
    // what it wrote stays.
    let held_widgets = Rc::new(RefCell::new(Some(Rc::clone(&widgets))));
    dialog.connect_closed({
        let held_widgets = Rc::clone(&held_widgets);
        let running = Rc::clone(&running);
        let source = source.clone();
        move |_| {
            if running.get() {
                source.musid_sync_cancel();
            }
            held_widgets.borrow_mut().take();
        }
    });
    {
        let source = source.clone();
        widgets
            .stop_btn
            .connect_clicked(move |_| source.musid_sync_cancel());
    }

    for (action, btn) in [
        ("schedule", schedule),
        ("stop", stop_schedule),
        ("history", history),
    ] {
        let draft = draft.clone();
        let interval = interval.clone();
        let source = source.clone();
        let weak = weak_widgets.clone();
        btn.connect_clicked(move |_| {
            let Some(widgets) = weak.upgrade() else {
                return;
            };
            let days = if action == "schedule" {
                [1, 7, 30]
                    .get(interval.selected() as usize)
                    .copied()
                    .unwrap_or(7)
            } else {
                0
            };
            let plan = {
                let state = draft.borrow();
                if days > 0
                    && (state.options != MusidSyncOptions::default() || state.plans.len() != 1)
                {
                    sync_show_preview(
                        &widgets.preview,
                        &tr("Preview one-way additions to an existing playlist first."),
                        true,
                    );
                    return;
                }
                state.plans.first().cloned()
            };
            let source = source.clone();
            glib::spawn_future_local(async move {
                if action != "history"
                    && let Err(e) = source.musid_schedule(plan, days).await
                {
                    sync_show_preview(&widgets.preview, &e.to_string(), true);
                    return;
                }
                let entries = source.musid_sync_history();
                sync_show_preview(
                    &widgets.preview,
                    &if entries.is_empty() {
                        tr("Nothing here yet")
                    } else {
                        entries.join("\n")
                    },
                    false,
                );
            });
        });
    }
    let preview_revision = Rc::new(Cell::new(0u64));
    let invalidate: Rc<dyn Fn()> = Rc::new({
        let draft = Rc::clone(&draft);
        let preview_revision = Rc::clone(&preview_revision);
        let weak_widgets = weak_widgets.clone();
        move || {
            preview_revision.set(preview_revision.get().wrapping_add(1));
            draft.borrow_mut().plans.clear();
            if let Some(widgets) = weak_widgets.upgrade() {
                sync_show_preview(&widgets.preview, &sync_hint(), false);
                widgets.sync_btn.set_sensitive(false);
            }
        }
    });

    // Where the redraw reaches itself from once a service's collections were read.
    let again: Rc<RefCell<Option<std::rc::Weak<dyn Fn()>>>> = Rc::new(RefCell::new(None));

    // Shows the draft in the dialog, reading a service's collections when they are first asked for.
    let redraw: Rc<dyn Fn()> = Rc::new({
        let again = Rc::clone(&again);
        let weak_widgets = weak_widgets.clone();
        let weak_shell = weak_shell.clone();
        let updating = Rc::clone(&updating);
        let draft = Rc::clone(&draft);
        let source = source.clone();
        move || {
            let Some(widgets) = weak_widgets.upgrade() else {
                return;
            };
            let mut reading = Vec::new();
            updating.set(true);
            {
                let mut draft = draft.borrow_mut();
                let names: Vec<String> =
                    draft.providers.iter().map(|info| tr(&info.name)).collect();
                let from = draft
                    .providers
                    .iter()
                    .position(|info| info.id == draft.from_provider)
                    .unwrap_or(0);
                if let Some(info) = draft.providers.get(from) {
                    draft.from_provider = info.id.clone();
                }
                sync_combo(&widgets.from_service, &names, from);
                let from_provider = draft.from_provider.clone();
                let chosen = draft.from_collection.clone();
                let read = draft.read_collections(&from_provider, &mut reading);
                draft.from_collection =
                    sync_collections_combo(&widgets.from_collection, read, None, |collections| {
                        Some(
                            chosen
                                .as_deref()
                                .and_then(|id| {
                                    collections
                                        .iter()
                                        .position(|collection| collection.id == id)
                                })
                                .unwrap_or(0),
                        )
                    })
                    .map(|collection| collection.id);

                // Nobody syncs a service into itself.
                if draft.to_provider == draft.from_provider
                    && let Some(other) = draft
                        .providers
                        .iter()
                        .find(|info| info.id != draft.from_provider)
                {
                    draft.to_provider = other.id.clone();
                }
                let others: Vec<usize> = (0..draft.providers.len())
                    .filter(|index| draft.providers[*index].id != draft.from_provider)
                    .collect();
                let names: Vec<String> = others
                    .iter()
                    .map(|index| tr(&draft.providers[*index].name))
                    .collect();
                let selected = others
                    .iter()
                    .position(|index| draft.providers[*index].id == draft.to_provider)
                    .unwrap_or(0);
                if let Some(index) = others.get(selected) {
                    draft.to_provider = draft.providers[*index].id.clone();
                }
                sync_combo(&widgets.to_service, &names, selected);

                let to_provider = draft.to_provider.clone();
                let read = draft.read_collections(&to_provider, &mut reading);
                let to = draft.to.clone();
                let chosen = sync_collections_combo(
                    &widgets.to_collection,
                    read,
                    Some(tr("A new playlist")),
                    |collections| match &to {
                        SyncTo::Playlist(id) => collections
                            .iter()
                            .position(|collection| &collection.id == id),
                        _ => None,
                    },
                );
                // Until they are read, the target stays what it was. A playlist the account no
                // longer has gives way to the first, or to a new one when there is none.
                if draft
                    .collections
                    .get(&to_provider)
                    .is_some_and(|read| matches!(read, SyncRead::Read(_)))
                {
                    draft.to = chosen
                        .map_or_else(|| SyncTo::New, |collection| SyncTo::Playlist(collection.id));
                }
                widgets.new_name.set_visible(draft.to == SyncTo::New);
                if widgets.new_name.text() != draft.new_name {
                    widgets.new_name.set_text(&draft.new_name);
                }
                sync_combo(
                    &widgets.direction,
                    &[tr("One way"), tr("Both ways")],
                    usize::from(draft.options.direction == MusidSyncDirection::Bidirectional),
                );
                sync_combo(
                    &widgets.policy,
                    &[tr("Keep them"), tr("Remove them")],
                    usize::from(draft.options.policy == MusidSyncPolicy::Mirror),
                );
            }
            updating.set(false);
            // The services whose collections were asked for first are read now.
            for provider_id in reading {
                let source = source.clone();
                let draft = Rc::clone(&draft);
                let redraw = again.borrow().as_ref().and_then(std::rc::Weak::upgrade);
                let weak_shell = weak_shell.clone();
                glib::spawn_future_local(async move {
                    let read = source.musid_sync_collections(provider_id.clone()).await;
                    if let Err(error) = &read
                        && let Some(shell) = weak_shell.upgrade()
                    {
                        shell
                            .control_feedback
                            .show_feedback_toast(error.to_string());
                    }
                    // A service that could not be read says so, until the dialog is opened again.
                    draft.borrow_mut().collections.insert(
                        provider_id,
                        match read {
                            Ok(collections) => SyncRead::Read(collections),
                            Err(_) => SyncRead::Failed,
                        },
                    );
                    if let Some(redraw) = redraw {
                        redraw();
                    }
                });
            }
        }
    });
    *again.borrow_mut() = Some(Rc::downgrade(&redraw));
    {
        let draft = Rc::clone(&draft);
        let invalidate = Rc::clone(&invalidate);
        let redraw = Rc::clone(&redraw);
        let updating = Rc::clone(&updating);
        widgets.from_service.connect_selected_notify(move |row| {
            if updating.get() {
                return;
            }
            let chosen = {
                let state = draft.borrow();
                state
                    .providers
                    .get(row.selected() as usize)
                    .filter(|info| info.id != state.from_provider)
                    .map(|info| info.id.clone())
            };
            let Some(provider) = chosen else {
                return;
            };
            // Another service's collections are other ones.
            let mut draft = draft.borrow_mut();
            draft.from_provider = provider;
            draft.from_collection = None;
            drop(draft);
            invalidate();
            redraw();
        });
    }
    {
        let draft = Rc::clone(&draft);
        let invalidate = Rc::clone(&invalidate);
        let redraw = Rc::clone(&redraw);
        let updating = Rc::clone(&updating);
        widgets.from_collection.connect_selected_notify(move |row| {
            if updating.get() {
                return;
            }
            let chosen = {
                let state = draft.borrow();
                state
                    .collections_of(&state.from_provider)
                    .and_then(|collections| collections.get(row.selected() as usize))
                    .filter(|collection| {
                        Some(collection.id.as_str()) != state.from_collection.as_deref()
                    })
                    .map(|collection| collection.id.clone())
            };
            let Some(id) = chosen else {
                return;
            };
            draft.borrow_mut().from_collection = Some(id);
            invalidate();
            redraw();
        });
    }
    {
        let draft = Rc::clone(&draft);
        let invalidate = Rc::clone(&invalidate);
        let redraw = Rc::clone(&redraw);
        let updating = Rc::clone(&updating);
        widgets.to_service.connect_selected_notify(move |row| {
            if updating.get() {
                return;
            }
            let chosen = {
                let state = draft.borrow();
                state
                    .providers
                    .iter()
                    .filter(|info| info.id != state.from_provider)
                    .nth(row.selected() as usize)
                    .filter(|info| info.id != state.to_provider)
                    .map(|info| info.id.clone())
            };
            let Some(provider) = chosen else {
                return;
            };
            let mut draft = draft.borrow_mut();
            draft.to_provider = provider;
            // The first playlist the account has, or a new one when it has none.
            draft.to = SyncTo::First;
            drop(draft);
            invalidate();
            redraw();
        });
    }
    {
        let draft = Rc::clone(&draft);
        let invalidate = Rc::clone(&invalidate);
        let redraw = Rc::clone(&redraw);
        let updating = Rc::clone(&updating);
        widgets.to_collection.connect_selected_notify(move |row| {
            if updating.get() {
                return;
            }
            let chosen = {
                let state = draft.borrow();
                // Before the first playlist of the account, the row offers a new one.
                let id = row.selected().checked_sub(1).and_then(|index| {
                    state
                        .collections_of(&state.to_provider)
                        .and_then(|collections| collections.get(index as usize))
                        .map(|collection| collection.id.clone())
                });
                match id {
                    Some(id) => SyncTo::Playlist(id),
                    None => SyncTo::New,
                }
            };
            {
                let mut draft = draft.borrow_mut();
                if draft.to == chosen {
                    return;
                }
                // A new playlist takes the source's name until the owner gives it one.
                if chosen == SyncTo::New
                    && draft.new_name.trim().is_empty()
                    && let Some(name) = draft
                        .from_collection
                        .as_ref()
                        .and_then(|id| draft.collection(&draft.from_provider, id))
                        .map(|collection| collection.name)
                {
                    draft.new_name = name;
                }
                draft.to = chosen;
            }
            invalidate();
            redraw();
        });
    }
    {
        let draft = Rc::clone(&draft);
        let invalidate = Rc::clone(&invalidate);
        let updating = Rc::clone(&updating);
        widgets.new_name.connect_text_notify(move |row| {
            if updating.get() {
                return;
            }
            let text = row.text().to_string();
            let changed = {
                let mut draft = draft.borrow_mut();
                if text == draft.new_name {
                    false
                } else {
                    draft.new_name = text;
                    true
                }
            };
            if changed {
                invalidate();
            }
        });
    }
    for (row, both) in [(&widgets.direction, true), (&widgets.policy, false)] {
        let draft = Rc::clone(&draft);
        let invalidate = Rc::clone(&invalidate);
        let updating = Rc::clone(&updating);
        row.connect_selected_notify(move |row| {
            if updating.get() {
                return;
            }
            let changed = {
                let mut draft = draft.borrow_mut();
                if both {
                    let direction = if row.selected() == 1 {
                        MusidSyncDirection::Bidirectional
                    } else {
                        MusidSyncDirection::SourceToTarget
                    };
                    if direction == draft.options.direction {
                        false
                    } else {
                        draft.options.direction = direction;
                        true
                    }
                } else {
                    let policy = if row.selected() == 1 {
                        MusidSyncPolicy::Mirror
                    } else {
                        MusidSyncPolicy::Additive
                    };
                    if policy == draft.options.policy {
                        false
                    } else {
                        draft.options.policy = policy;
                        true
                    }
                }
            };
            if changed {
                invalidate();
            }
        });
    }
    {
        let draft = Rc::clone(&draft);
        let weak_widgets = weak_widgets.clone();
        let source = source.clone();
        let preview_revision = Rc::clone(&preview_revision);
        let invalidate = Rc::clone(&invalidate);
        widgets.preview_btn.connect_clicked(move |_| {
            invalidate();
            let revision = preview_revision.get();
            let (selection, options) = {
                let state = draft.borrow();
                (state.selection(), state.options)
            };
            let Some(widgets) = weak_widgets.upgrade() else {
                return;
            };
            // Nothing can be compared without a playlist of the source and a target.
            let Some((collection, target)) = selection else {
                sync_show_preview(
                    &widgets.preview,
                    &tr("Choose a playlist and a target"),
                    false,
                );
                return;
            };
            sync_show_preview(
                &widgets.preview,
                &tr("Comparing the two collections..."),
                false,
            );
            widgets.preview_btn.set_sensitive(false);
            let draft = Rc::clone(&draft);
            let weak_widgets = weak_widgets.clone();
            let source = source.clone();
            let preview_revision = Rc::clone(&preview_revision);
            glib::spawn_future_local(async move {
                let plans = source.musid_sync_plan(collection, target, options).await;
                let Some(widgets) = weak_widgets.upgrade() else {
                    return;
                };
                widgets.preview_btn.set_sensitive(true);
                if preview_revision.get() != revision {
                    return;
                }
                match plans {
                    Ok(plans) => {
                        let text = plans
                            .iter()
                            .map(sync_plan_text)
                            .collect::<Vec<_>>()
                            .join("\n");
                        sync_show_preview(&widgets.preview, &text, false);
                        widgets.sync_btn.set_sensitive(true);
                        draft.borrow_mut().plans = plans;
                    }
                    Err(error) => {
                        sync_show_preview(&widgets.preview, &error.to_string(), true);
                    }
                }
            });
        });
    }
    {
        let draft = Rc::clone(&draft);
        let weak_widgets = weak_widgets.clone();
        let running = Rc::clone(&running);
        let source = source.clone();
        widgets.sync_btn.connect_clicked(move |_| {
            let (plans, options) = {
                let state = draft.borrow();
                (state.plans.clone(), state.options)
            };
            if plans.is_empty() {
                return;
            }
            let Some(widgets) = weak_widgets.upgrade() else {
                return;
            };
            running.set(true);
            sync_running(&widgets, true);
            // The run says nothing until it ends, so where it is gets read as it goes.
            let ticking = Rc::clone(&running);
            let label = widgets.preview.clone();
            let ticked = source.clone();
            glib::timeout_add_local(Duration::from_millis(250), move || {
                if !ticking.get() {
                    return glib::ControlFlow::Break;
                }
                label.set_text(&sync_progress_text(&ticked.musid_sync_progress()));
                glib::ControlFlow::Continue
            });
            let ended = Rc::clone(&running);
            let draft = Rc::clone(&draft);
            let weak_widgets = weak_widgets.clone();
            let source = source.clone();
            glib::spawn_future_local(async move {
                let reports = source.musid_sync_run(plans, options).await;
                ended.set(false);
                draft.borrow_mut().plans.clear();
                let Some(widgets) = weak_widgets.upgrade() else {
                    return;
                };
                sync_running(&widgets, false);
                match reports {
                    Ok(reports) => {
                        let text = reports
                            .iter()
                            .map(sync_report_text)
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        sync_show_preview(
                            &widgets.preview,
                            &text,
                            reports.iter().any(|report| report.error.is_some()),
                        );
                    }
                    Err(error) => {
                        sync_show_preview(&widgets.preview, &error.to_string(), true);
                    }
                }
            });
        });
    }

    redraw();
    // As tall as the form and the message area, up to the large popup height.
    crate::widgets::popup::present_settings_dialog(&dialog, &shell.chrome.window);
}

/// What the QR dialog says while a login waits: the provider's own word (risk control, the
/// network, a busy server) when it sent one, else `fallback`.
fn qr_status_text(poll: &MusidQrPoll, fallback: String) -> String {
    if poll.message.trim().is_empty() {
        fallback
    } else {
        poll.message.clone()
    }
}

fn present_qr_login_dialog(
    shell: &Rc<Shell>,
    provider: &MusidProviderInfo,
    wechat: bool,
    on_done: Rc<dyn Fn()>,
) {
    let heading = if wechat {
        format!("{} · {}", tr(&provider.name), tr("WeChat QR"))
    } else {
        tr(&provider.name)
    };
    let dialog = adw::Dialog::builder()
        .title(&heading)
        .content_width(360)
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());

    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(16)
        .margin_bottom(20)
        .margin_start(20)
        .margin_end(20)
        .halign(gtk::Align::Center)
        .build();

    let picture = gtk::Picture::builder()
        .width_request(220)
        .height_request(220)
        .halign(gtk::Align::Center)
        .can_shrink(true)
        .build();
    let status_label = gtk::Label::builder()
        .label(tr("Generating QR code..."))
        .wrap(true)
        .justify(gtk::Justification::Center)
        .build();
    let refresh_btn = gtk::Button::builder()
        .label(tr("Refresh QR Code"))
        .halign(gtk::Align::Center)
        .sensitive(false)
        .build();

    body.append(&picture);
    body.append(&status_label);
    body.append(&refresh_btn);
    toolbar.set_content(Some(&body));
    dialog.set_child(Some(&toolbar));

    let active_task: Rc<RefCell<Option<glib::JoinHandle<()>>>> = Rc::new(RefCell::new(None));
    let cancel_on_close = Rc::clone(&active_task);
    dialog.connect_closed(move |_| {
        if let Some(task) = cancel_on_close.borrow_mut().take() {
            task.abort();
        }
    });

    let start_round: Rc<dyn Fn()> = {
        let source = shell.products.source.clone();
        let provider_id = provider.id.clone();
        let picture = picture.downgrade();
        let status_label = status_label.downgrade();
        let refresh_btn_weak = refresh_btn.downgrade();
        let dialog_weak = dialog.downgrade();
        let weak_shell = Rc::downgrade(shell);
        let active_task = Rc::clone(&active_task);
        let on_done = Rc::clone(&on_done);
        Rc::new(move || {
            if let Some(prev) = active_task.borrow_mut().take() {
                prev.abort();
            }
            if let Some(label) = status_label.upgrade() {
                label.set_label(&tr("Generating QR code..."));
            }
            if let Some(btn) = refresh_btn_weak.upgrade() {
                btn.set_sensitive(false);
            }
            let source = source.clone();
            let provider_id = provider_id.clone();
            let picture = picture.clone();
            let status_label = status_label.clone();
            let refresh_btn_weak = refresh_btn_weak.clone();
            let dialog_weak = dialog_weak.clone();
            let weak_shell = weak_shell.clone();
            let on_done = Rc::clone(&on_done);
            let handle = glib::spawn_future_local(async move {
                // A code that expires is replaced this many times in a row before the dialog
                // stops and leaves Refresh to start again.
                const QR_RENEWALS: u8 = 5;
                let mut renewals = 0u8;
                loop {
                    let started = if wechat {
                        source
                            .musid_start_wechat_qr_login(provider_id.clone())
                            .await
                    } else {
                        source.musid_start_qr_login(provider_id.clone()).await
                    };
                    let session = match started {
                        Ok(session) => session,
                        Err(error) => {
                            if let Some(label) = status_label.upgrade() {
                                label.set_label(&error.to_string());
                            }
                            if let Some(btn) = refresh_btn_weak.upgrade() {
                                btn.set_sensitive(true);
                            }
                            return;
                        }
                    };
                    if let Some(pic) = picture.upgrade() {
                        let bytes = glib::Bytes::from_owned(session.png_bytes);
                        if let Ok(texture) = gdk::Texture::from_bytes(&bytes) {
                            pic.set_paintable(Some(&texture));
                        }
                    }
                    if let Some(label) = status_label.upgrade() {
                        label.set_label(&tr("Scan with the mobile app to sign in"));
                    }
                    if let Some(btn) = refresh_btn_weak.upgrade() {
                        btn.set_sensitive(true);
                    }

                    // Falls through once the code expired; every other outcome leaves the future.
                    loop {
                        glib::timeout_future(Duration::from_secs(2)).await;
                        if dialog_weak.upgrade().is_none() {
                            return;
                        }
                        match source
                            .musid_poll_qr_login(provider_id.clone(), session.key.clone())
                            .await
                        {
                            Ok(poll) => match poll.state {
                                MusidQrPollState::Waiting => {
                                    if let Some(label) = status_label.upgrade() {
                                        label.set_label(&qr_status_text(
                                            &poll,
                                            tr("Scan with the mobile app to sign in"),
                                        ));
                                    }
                                }
                                MusidQrPollState::Scanned => {
                                    if let Some(label) = status_label.upgrade() {
                                        label.set_label(&qr_status_text(
                                            &poll,
                                            tr("Scanned — confirm on your phone"),
                                        ));
                                    }
                                }
                                MusidQrPollState::Success => {
                                    on_done();
                                    if let Some(shell) = weak_shell.upgrade() {
                                        shell.control_feedback.show_feedback_toast(tr("Signed in"));
                                    }
                                    if let Some(dialog) = dialog_weak.upgrade() {
                                        dialog.close();
                                    }
                                    return;
                                }
                                MusidQrPollState::Expired => break,
                                MusidQrPollState::Failed => {
                                    if let Some(label) = status_label.upgrade() {
                                        label.set_label(&qr_status_text(
                                            &poll,
                                            tr("QR login failed"),
                                        ));
                                    }
                                    return;
                                }
                            },
                            Err(error) => {
                                if let Some(label) = status_label.upgrade() {
                                    label.set_label(&error.to_string());
                                }
                                return;
                            }
                        }
                    }
                    if renewals >= QR_RENEWALS {
                        if let Some(label) = status_label.upgrade() {
                            label.set_label(&tr_with(
                                "QR code expired {count} times in a row — click Refresh QR Code to try again",
                                &[("count", &renewals.to_string())],
                            ));
                        }
                        return;
                    }
                    renewals += 1;
                    if let Some(label) = status_label.upgrade() {
                        label.set_label(&tr("QR code expired — generating a new one..."));
                    }
                    if let Some(btn) = refresh_btn_weak.upgrade() {
                        btn.set_sensitive(false);
                    }
                }
            });
            *active_task.borrow_mut() = Some(handle);
        })
    };

    let restart = Rc::clone(&start_round);
    refresh_btn.connect_clicked(move |_| {
        restart();
    });

    present_light_dismiss_dialog(&dialog, &shell.chrome.window);
    start_round();
}

fn present_cookie_dialog(shell: &Rc<Shell>, provider: &MusidProviderInfo, on_done: Rc<dyn Fn()>) {
    let dialog = adw::Dialog::builder()
        .title(&format!("{} · {}", tr(&provider.name), tr("Cookies")))
        .content_width(440)
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());

    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(16)
        .margin_bottom(20)
        .margin_start(20)
        .margin_end(20)
        .build();

    let hint = gtk::Label::builder()
        .label(tr("Paste a browser Cookie header (key=value; ...)"))
        .xalign(0.0)
        .wrap(true)
        .build();
    let entry = gtk::Entry::builder()
        .placeholder_text("MUSIC_U=...; / uin=...; qm_keyst=...; / SESSDATA=...;")
        .build();
    let save_btn = gtk::Button::builder()
        .label(tr("Save"))
        .halign(gtk::Align::End)
        .build();
    save_btn.add_css_class("suggested-action");

    let source = shell.products.source.clone();
    let provider_id = provider.id.clone();
    let weak_shell = Rc::downgrade(shell);
    let dialog_weak = dialog.downgrade();
    let entry_ref = entry.clone();
    // Saving fsyncs the session file off the main thread; the button waits for it.
    save_btn.connect_clicked(move |btn| {
        let text = entry_ref.text().trim().to_string();
        btn.set_sensitive(false);
        let btn_weak = btn.downgrade();
        let source = source.clone();
        let provider_id = provider_id.clone();
        let weak_shell = weak_shell.clone();
        let dialog_weak = dialog_weak.clone();
        let on_done = Rc::clone(&on_done);
        glib::spawn_future_local(async move {
            match source.musid_set_cookies_async(provider_id, text).await {
                Ok(()) => {
                    on_done();
                    if let Some(shell) = weak_shell.upgrade() {
                        shell
                            .control_feedback
                            .show_feedback_toast(tr("Cookies saved"));
                    }
                    if let Some(dialog) = dialog_weak.upgrade() {
                        dialog.close();
                    }
                }
                Err(error) => {
                    if let Some(shell) = weak_shell.upgrade() {
                        shell
                            .control_feedback
                            .show_feedback_toast(error.to_string());
                    }
                }
            }
            if let Some(btn) = btn_weak.upgrade() {
                btn.set_sensitive(true);
            }
        });
    });
    let save_for_activate = save_btn.downgrade();
    entry.connect_activate(move |_| {
        if let Some(save) = save_for_activate.upgrade()
            && save.is_sensitive()
        {
            save.emit_clicked();
        }
    });

    body.append(&hint);
    body.append(&entry);
    body.append(&save_btn);
    toolbar.set_content(Some(&body));
    dialog.set_child(Some(&toolbar));
    present_light_dismiss_dialog(&dialog, &shell.chrome.window);
}

pub(in crate::preferences::preferences) fn lx_status_summary(state: &MusidLxState) -> String {
    let active: Vec<&str> = state
        .scripts
        .iter()
        .filter(|s| s.enabled)
        .map(|s| s.name.as_str())
        .collect();
    if active.is_empty() {
        if state.scripts.is_empty() {
            tr("None")
        } else {
            tr("Off")
        }
    } else {
        active.join(", ")
    }
}

fn lx_platform_display_name(code: &str) -> String {
    match code {
        "wy" => tr("NetEase Cloud Music"),
        "tx" => tr("QQ Music"),
        "kg" => tr("KuGou Music"),
        "kw" => tr("KuWo Music"),
        "mg" => tr("Migu Music"),
        other => other.to_owned(),
    }
}

fn format_lx_script_subtitle(script: &MusidLxScriptInfo) -> String {
    if script.requires_local_approval {
        return tr("Imported from the web controller. Enable it here to approve and run it.");
    }
    if let Some(ref error) = script.last_error {
        return format!("{}: {error}", tr("Initialization failed"));
    }
    let platforms = if script.platforms.is_empty() {
        tr("Ready")
    } else {
        script
            .platforms
            .iter()
            .map(|code| lx_platform_display_name(code))
            .collect::<Vec<_>>()
            .join(" / ")
    };
    let qualities = if script.qualities.is_empty() {
        String::new()
    } else {
        format!(" · {}", script.qualities.join(" / "))
    };
    let mut parts = vec![format!("{platforms}{qualities}")];
    if !script.author.is_empty() {
        parts.push(script.author.clone());
    } else if !script.description.is_empty() {
        parts.push(script.description.clone());
    }
    parts.join(" · ")
}

/// The group's description by whether `node` was found; it arrives with the state.
fn lx_description(node_available: bool) -> String {
    if node_available {
        tr(
            "Import LX Music (.js) custom audio source scripts to unlock high-bitrate and VIP streams across NetEase, QQ Music, KuGou, KuWo, and Migu",
        )
    } else {
        tr(
            "Node.js (>= 20) was not detected in PATH — install Node.js to execute LX Music custom source scripts",
        )
    }
}

pub(in crate::preferences::preferences) fn build_lx_sources_group(
    shell: &Rc<Shell>,
    on_changed: Option<Rc<dyn Fn()>>,
) -> adw::PreferencesGroup {
    // Whether `node` was found is part of the state, so the description waits for it.
    let group = adw::PreferencesGroup::builder()
        .title(tr("LX Music Custom Sources"))
        .build();

    let prefer_row = adw::SwitchRow::builder()
        .title(tr("Prefer LX custom sources"))
        .subtitle(tr(
            "Query enabled LX scripts before built-in providers when resolving playback streams",
        ))
        .build();
    prefer_row.set_use_markup(false);
    group.add(&prefer_row);

    let url_row = adw::EntryRow::builder().title(tr("Script URL")).build();
    url_row.set_use_markup(false);
    let import_url_btn = gtk::Button::builder()
        .label(tr("Import"))
        .valign(gtk::Align::Center)
        .build();
    import_url_btn.add_css_class("suggested-action");
    url_row.add_suffix(&import_url_btn);
    connect_entry_row_activation(&url_row, &import_url_btn);
    group.add(&url_row);

    // One action a row. Two buttons beside the text took the whole row on a narrow page and
    // left its title and subtitle a letter a line.
    let file_row = adw::ActionRow::builder()
        .title(tr("Import Local Script"))
        .title_lines(1)
        .subtitle(tr("Choose a local .js custom source file from disk"))
        .subtitle_lines(2)
        .build();
    file_row.set_use_markup(false);
    let pick_file_btn = gtk::Button::builder()
        .label(tr("Choose File..."))
        .valign(gtk::Align::Center)
        .build();
    file_row.add_suffix(&pick_file_btn);
    group.add(&file_row);

    // Shown once the state says a VoiceFox installation lists scripts.
    let voicefox_row = adw::ActionRow::builder()
        .title(tr("Import from VoiceFox"))
        .title_lines(1)
        .subtitle(tr(
            "Add every custom source script a VoiceFox installation lists",
        ))
        .subtitle_lines(2)
        .activatable(true)
        .visible(false)
        .build();
    voicefox_row.set_use_markup(false);
    group.add(&voicefox_row);

    let dynamic_rows: Rc<RefCell<Vec<adw::ActionRow>>> = Rc::new(RefCell::new(Vec::new()));
    let syncing_prefer = Rc::new(Cell::new(false));

    let notify_change: Rc<dyn Fn()> = {
        let on_changed = on_changed.clone();
        Rc::new(move || {
            if let Some(ref cb) = on_changed {
                cb();
            }
        })
    };

    // `rebuild` once it exists, weakly: the rows reach it through `redraw`, and a strong hold
    // would keep the function that holds the rows alive as long as a row is.
    let rebuild_holder: Rc<RefCell<Option<std::rc::Weak<dyn Fn()>>>> = Rc::new(RefCell::new(None));
    // What a script row's button runs once it changed a script, to draw the rows again.
    let redraw: Rc<dyn Fn()> = {
        let rebuild_holder = Rc::clone(&rebuild_holder);
        Rc::new(move || {
            let refresh = match &*rebuild_holder.borrow() {
                Some(rebuild) => rebuild.upgrade(),
                None => None,
            };
            if let Some(refresh) = refresh {
                refresh();
            }
        })
    };
    // Reads the state off the main thread (the first read probes `node`, each rereads the
    // VoiceFox folder) and draws the rows from it.
    let rebuild: Rc<dyn Fn()> = {
        let redraw = Rc::clone(&redraw);
        let group_weak = group.downgrade();
        let prefer_weak = prefer_row.downgrade();
        let vf_btn_weak = voicefox_row.downgrade();
        let dynamic_rows = Rc::clone(&dynamic_rows);
        let syncing_prefer = Rc::clone(&syncing_prefer);
        let source = shell.products.source.clone();
        let weak_shell = Rc::downgrade(shell);
        let notify_change = Rc::clone(&notify_change);

        Rc::new(move || {
            let redraw = Rc::clone(&redraw);
            let group_weak = group_weak.clone();
            let prefer_weak = prefer_weak.clone();
            let vf_btn_weak = vf_btn_weak.clone();
            let dynamic_rows = Rc::clone(&dynamic_rows);
            let syncing_prefer = Rc::clone(&syncing_prefer);
            let source = source.clone();
            let weak_shell = weak_shell.clone();
            let notify_change = Rc::clone(&notify_change);

            glib::spawn_future_local(async move {
                let state = source.musid_lx_state_async().await;
                let Some(group) = group_weak.upgrade() else {
                    return;
                };
                group.set_description(Some(&lx_description(state.node_available)));
                if let Some(prefer) = prefer_weak.upgrade()
                    && prefer.is_active() != state.prefer_lx
                {
                    syncing_prefer.set(true);
                    prefer.set_active(state.prefer_lx);
                    syncing_prefer.set(false);
                }
                if let Some(vf_btn) = vf_btn_weak.upgrade() {
                    vf_btn.set_visible(state.voicefox_importable > 0);
                }

                // A row drawn before leaves the group here; unparenting makes sure nothing
                // holds it once it is dropped.
                for old in dynamic_rows.borrow_mut().drain(..) {
                    group.remove(&old);
                    old.unparent();
                }

                let count = state.scripts.len();
                for (index, script) in state.scripts.into_iter().enumerate() {
                    let heading = if script.version.is_empty() {
                        script.name.clone()
                    } else {
                        format!("{} · {}", script.name, script.version)
                    };
                    let row = adw::ActionRow::builder()
                        .title(&heading)
                        .subtitle(format_lx_script_subtitle(&script))
                        .subtitle_lines(3)
                        .build();
                    row.set_use_markup(false);
                    row.set_tooltip_text(Some(&script.origin));

                    let controls = gtk::Box::builder()
                        .orientation(gtk::Orientation::Horizontal)
                        .spacing(4)
                        .valign(gtk::Align::Center)
                        .build();

                    let toggle = gtk::Switch::builder()
                        .active(script.enabled)
                        .valign(gtk::Align::Center)
                        .build();
                    {
                        let source = source.clone();
                        let script_id = script.id.clone();
                        let weak_shell = weak_shell.clone();
                        let notify_change = Rc::clone(&notify_change);
                        let redraw = Rc::clone(&redraw);
                        toggle.connect_state_set(move |switch, active| {
                            switch.set_sensitive(false);
                            let source = source.clone();
                            let script_id = script_id.clone();
                            let weak_shell = weak_shell.clone();
                            let notify_change = Rc::clone(&notify_change);
                            let redraw = Rc::clone(&redraw);
                            glib::spawn_future_local(async move {
                                if let Err(err) =
                                    source.musid_lx_set_enabled_async(script_id, active).await
                                    && let Some(shell) = weak_shell.upgrade()
                                {
                                    shell.control_feedback.show_feedback_toast(err.to_string());
                                }
                                notify_change();
                                redraw();
                            });
                            glib::Propagation::Proceed
                        });
                    }
                    controls.append(&toggle);

                    if index > 0 {
                        let up_btn = gtk::Button::builder()
                            .label("↑")
                            .tooltip_text(tr("Move Up"))
                            .valign(gtk::Align::Center)
                            .build();
                        up_btn.add_css_class("flat");
                        let source = source.clone();
                        let script_id = script.id.clone();
                        let notify_change = Rc::clone(&notify_change);
                        let redraw = Rc::clone(&redraw);
                        up_btn.connect_clicked(move |btn| {
                            btn.set_sensitive(false);
                            let source = source.clone();
                            let script_id = script_id.clone();
                            let notify_change = Rc::clone(&notify_change);
                            let redraw = Rc::clone(&redraw);
                            glib::spawn_future_local(async move {
                                let _ = source.musid_lx_move_async(script_id, -1).await;
                                notify_change();
                                redraw();
                            });
                        });
                        controls.append(&up_btn);
                    }

                    if index + 1 < count {
                        let down_btn = gtk::Button::builder()
                            .label("↓")
                            .tooltip_text(tr("Move Down"))
                            .valign(gtk::Align::Center)
                            .build();
                        down_btn.add_css_class("flat");
                        let source = source.clone();
                        let script_id = script.id.clone();
                        let notify_change = Rc::clone(&notify_change);
                        let redraw = Rc::clone(&redraw);
                        down_btn.connect_clicked(move |btn| {
                            btn.set_sensitive(false);
                            let source = source.clone();
                            let script_id = script_id.clone();
                            let notify_change = Rc::clone(&notify_change);
                            let redraw = Rc::clone(&redraw);
                            glib::spawn_future_local(async move {
                                let _ = source.musid_lx_move_async(script_id, 1).await;
                                notify_change();
                                redraw();
                            });
                        });
                        controls.append(&down_btn);
                    }

                    let reload_btn = gtk::Button::builder()
                        .icon_name("rufin-view-refresh-symbolic")
                        .tooltip_text(tr("Reload Script"))
                        .valign(gtk::Align::Center)
                        .build();
                    reload_btn.add_css_class("flat");
                    {
                        let source = source.clone();
                        let script_id = script.id.clone();
                        let weak_shell = weak_shell.clone();
                        let notify_change = Rc::clone(&notify_change);
                        let redraw = Rc::clone(&redraw);
                        reload_btn.connect_clicked(move |btn| {
                            btn.set_sensitive(false);
                            let btn_weak = btn.downgrade();
                            let source = source.clone();
                            let script_id = script_id.clone();
                            let weak_shell = weak_shell.clone();
                            let notify_change = Rc::clone(&notify_change);
                            let redraw = Rc::clone(&redraw);
                            glib::spawn_future_local(async move {
                                match source.musid_lx_reload(script_id).await {
                                    Ok(info) => {
                                        if let Some(shell) = weak_shell.upgrade() {
                                            let msg = match info.last_error {
                                                Some(err) => {
                                                    format!(
                                                        "{}: {err}",
                                                        tr("Initialization failed")
                                                    )
                                                }
                                                None => {
                                                    format!("{}: {}", tr("Reloaded"), info.name)
                                                }
                                            };
                                            shell.control_feedback.show_feedback_toast(msg);
                                        }
                                    }
                                    Err(err) => {
                                        if let Some(shell) = weak_shell.upgrade() {
                                            shell
                                                .control_feedback
                                                .show_feedback_toast(err.to_string());
                                        }
                                    }
                                }
                                if let Some(btn) = btn_weak.upgrade() {
                                    btn.set_sensitive(true);
                                }
                                notify_change();
                                redraw();
                            });
                        });
                    }
                    controls.append(&reload_btn);

                    let remove_btn = gtk::Button::builder()
                        .icon_name("rufin-window-close-symbolic")
                        .tooltip_text(tr("Remove"))
                        .valign(gtk::Align::Center)
                        .build();
                    remove_btn.add_css_class("flat");
                    {
                        let source = source.clone();
                        let script_id = script.id.clone();
                        let weak_shell = weak_shell.clone();
                        let notify_change = Rc::clone(&notify_change);
                        let redraw = Rc::clone(&redraw);
                        remove_btn.connect_clicked(move |btn| {
                            btn.set_sensitive(false);
                            let source = source.clone();
                            let script_id = script_id.clone();
                            let weak_shell = weak_shell.clone();
                            let notify_change = Rc::clone(&notify_change);
                            let redraw = Rc::clone(&redraw);
                            glib::spawn_future_local(async move {
                                if let Err(err) = source.musid_lx_remove_async(script_id).await
                                    && let Some(shell) = weak_shell.upgrade()
                                {
                                    shell.control_feedback.show_feedback_toast(err.to_string());
                                }
                                notify_change();
                                redraw();
                            });
                        });
                    }
                    controls.append(&remove_btn);

                    row.add_suffix(&controls);
                    group.add(&row);
                    dynamic_rows.borrow_mut().push(row);
                }
            });
        })
    };
    *rebuild_holder.borrow_mut() = Some(Rc::downgrade(&rebuild));

    {
        let source = shell.products.source.clone();
        let syncing_prefer = Rc::clone(&syncing_prefer);
        let notify_change = Rc::clone(&notify_change);
        prefer_row.connect_active_notify(move |row| {
            if syncing_prefer.get() {
                return;
            }
            let prefer_lx = row.is_active();
            let source = source.clone();
            let notify_change = Rc::clone(&notify_change);
            glib::spawn_future_local(async move {
                source.musid_lx_set_prefer_async(prefer_lx).await;
                notify_change();
            });
        });
    }

    {
        let source = shell.products.source.clone();
        let weak_shell = Rc::downgrade(shell);
        let url_row_ref = url_row.clone();
        let rebuild = Rc::clone(&rebuild);
        let notify_change = Rc::clone(&notify_change);
        import_url_btn.connect_clicked(move |btn| {
            let input = url_row_ref.text().trim().to_string();
            if input.is_empty() {
                if let Some(shell) = weak_shell.upgrade() {
                    shell
                        .control_feedback
                        .show_feedback_toast(tr("Enter a script URL"));
                }
                return;
            }
            btn.set_sensitive(false);
            let btn_ref = btn.clone();
            let source = source.clone();
            let weak_shell = weak_shell.clone();
            let url_row_clear = url_row_ref.clone();
            let rebuild = Rc::clone(&rebuild);
            let notify_change = Rc::clone(&notify_change);
            glib::spawn_future_local(async move {
                match source.musid_lx_import_url(input).await {
                    Ok(info) => {
                        url_row_clear.set_text("");
                        if let Some(shell) = weak_shell.upgrade() {
                            let msg = match info.last_error {
                                Some(err) => format!("{}: {err}", tr("Initialization failed")),
                                None => format!("{}: {}", tr("Imported LX source"), info.name),
                            };
                            shell.control_feedback.show_feedback_toast(msg);
                        }
                        notify_change();
                        rebuild();
                    }
                    Err(err) => {
                        if let Some(shell) = weak_shell.upgrade() {
                            shell.control_feedback.show_feedback_toast(err.to_string());
                        }
                    }
                }
                btn_ref.set_sensitive(true);
            });
        });
    }

    {
        let source = shell.products.source.clone();
        let weak_shell = Rc::downgrade(shell);
        let rebuild = Rc::clone(&rebuild);
        let notify_change = Rc::clone(&notify_change);
        pick_file_btn.connect_clicked(move |btn| {
            let Some(shell) = weak_shell.upgrade() else {
                return;
            };
            let filter = gtk::FileFilter::new();
            filter.set_name(Some("JavaScript (*.js)"));
            filter.add_pattern("*.js");
            let filters = gio::ListStore::new::<gtk::FileFilter>();
            filters.append(&filter);
            let dialog = gtk::FileDialog::builder()
                .title(tr("Choose LX Music Script"))
                .filters(&filters)
                .default_filter(&filter)
                .build();
            let parent = shell.chrome.window.clone();
            let source = source.clone();
            let weak_shell = Rc::downgrade(&shell);
            let rebuild = Rc::clone(&rebuild);
            let notify_change = Rc::clone(&notify_change);
            let btn_ref = btn.clone();
            dialog.open(Some(&parent), None::<&gio::Cancellable>, move |result| {
                let Ok(file) = result else {
                    return;
                };
                let Some(path) = file.path() else {
                    return;
                };
                btn_ref.set_sensitive(false);
                let btn_done = btn_ref.clone();
                let source = source.clone();
                let weak_shell = weak_shell.clone();
                let rebuild = Rc::clone(&rebuild);
                let notify_change = Rc::clone(&notify_change);
                glib::spawn_future_local(async move {
                    match source.musid_lx_import_file(path).await {
                        Ok(info) => {
                            if let Some(shell) = weak_shell.upgrade() {
                                let msg = match info.last_error {
                                    Some(err) => {
                                        format!("{}: {err}", tr("Initialization failed"))
                                    }
                                    None => {
                                        format!("{}: {}", tr("Imported LX source"), info.name)
                                    }
                                };
                                shell.control_feedback.show_feedback_toast(msg);
                            }
                            notify_change();
                            rebuild();
                        }
                        Err(err) => {
                            if let Some(shell) = weak_shell.upgrade() {
                                shell.control_feedback.show_feedback_toast(err.to_string());
                            }
                        }
                    }
                    btn_done.set_sensitive(true);
                });
            });
        });
    }

    {
        let source = shell.products.source.clone();
        let weak_shell = Rc::downgrade(shell);
        let rebuild = Rc::clone(&rebuild);
        let notify_change = Rc::clone(&notify_change);
        voicefox_row.connect_activated(move |row| {
            row.set_sensitive(false);
            let row_ref = row.clone();
            let source = source.clone();
            let weak_shell = weak_shell.clone();
            let rebuild = Rc::clone(&rebuild);
            let notify_change = Rc::clone(&notify_change);
            glib::spawn_future_local(async move {
                match source.musid_lx_import_voicefox().await {
                    Ok(imported) => {
                        if let Some(shell) = weak_shell.upgrade() {
                            let names = imported
                                .iter()
                                .map(|s| s.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ");
                            shell.control_feedback.show_feedback_toast(format!(
                                "{}: {names}",
                                tr("Imported LX source")
                            ));
                        }
                        notify_change();
                        rebuild();
                    }
                    Err(err) => {
                        if let Some(shell) = weak_shell.upgrade() {
                            shell.control_feedback.show_feedback_toast(err.to_string());
                        }
                    }
                }
                row_ref.set_sensitive(true);
            });
        });
    }

    rebuild();
    group
}
