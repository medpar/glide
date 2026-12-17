//! Preferences: the Mac app's settings that apply here, and Sharing.

use crate::app;
use crate::sharing::SharingPage;
use adw::prelude::*;
use gtk::glib;
use std::cell::RefCell;
use std::rc::Rc;

const BITRATES: [(u32, &str); 6] =
    [(0, "Automatic"), (5_000, "5 Mbps"), (10_000, "10 Mbps"), (20_000, "20 Mbps"), (50_000, "50 Mbps"), (100_000, "100 Mbps")];

thread_local! {
    static OPEN: RefCell<Option<(adw::PreferencesDialog, Rc<SharingPage>)>> = const { RefCell::new(None) };
}

fn save(f: impl FnOnce(&mut crate::store::Settings)) {
    let app = app::get();
    let mut store = app.store.borrow_mut();
    f(&mut store.settings);
    store.save_settings();
}

/// Opens Preferences, on the page named (`"sharing"`).
pub fn show(page: Option<&str>) -> Option<adw::PreferencesDialog> {
    let app = app::get();
    if let Some((d, _)) = OPEN.with(|o| o.borrow().clone()) {
        if let Some(p) = page {
            d.set_visible_page_name(p);
        }
        return Some(d);
    }
    let settings = app.store.borrow().settings.clone();
    let dialog = adw::PreferencesDialog::builder()
        .title("Preferences")
        .search_enabled(false)
        .content_width(640)
        .content_height(700)
        .build();

    // General
    let general = adw::PreferencesPage::builder().title("General").icon_name("preferences-system-symbolic").name("general").build();
    let device = adw::PreferencesGroup::builder().description("How this computer appears in Glide on your PCs.").build();
    let name = adw::EntryRow::builder().title("Device name").text(settings.device_name_or_default()).show_apply_button(true).build();
    name.connect_apply(|r| {
        let v = r.text().trim().to_string();
        save(|s| s.device_name = if v == crate::store::computer_name() { String::new() } else { v });
    });
    device.add(&name);
    general.add(&device);

    let looks = adw::PreferencesGroup::new();
    let thumbs = adw::SwitchRow::builder().title("Show screenshots in thumbnails").active(settings.show_thumbnails).build();
    thumbs.connect_active_notify(|r| {
        let on = r.is_active();
        save(|s| s.show_thumbnails = on);
        if let Some(h) = app::get().home.borrow().as_ref() {
            h.refresh();
        }
    });
    looks.add(&thumbs);
    general.add(&looks);

    let updates = adw::PreferencesGroup::new();
    let auto = adw::SwitchRow::builder().title("Install updates automatically").active(settings.auto_update).build();
    auto.connect_active_notify(|r| {
        let on = r.is_active();
        save(|s| s.auto_update = on);
        // The sharing service updates Glide too; it follows the same choice.
        glib::spawn_future_local(async move {
            let _ = crate::sharing::control(serde_json::json!({"cmd": "set_auto_update", "value": on})).await;
        });
    });
    updates.add(&auto);
    let version = adw::ActionRow::builder().title(format!("Version {}", glide_core::VERSION)).build();
    let check = gtk::Button::builder().label("Check Now").valign(gtk::Align::Center).build();
    let d = dialog.downgrade();
    check.connect_clicked(move |b| {
        let (b, d) = (b.clone(), d.clone());
        b.set_sensitive(false);
        glib::spawn_future_local(async move {
            let text = crate::update::check_now().await;
            b.set_sensitive(true);
            if let Some(d) = d.upgrade() {
                d.add_toast(adw::Toast::new(&text));
            }
        });
    });
    version.add_suffix(&check);
    updates.add(&version);
    general.add(&updates);
    dialog.add(&general);

    // Advanced
    let advanced = adw::PreferencesPage::builder().title("Advanced").icon_name("applications-engineering-symbolic").name("advanced").build();
    let video = adw::PreferencesGroup::builder().description("HEVC keeps text sharper at the same bandwidth. Changes apply to new connections.").build();
    let hevc_ok = app.video_caps.hevc;
    let hevc = adw::SwitchRow::builder()
        .title("Use HEVC when the PC supports it")
        .active(settings.prefer_hevc && hevc_ok)
        .sensitive(hevc_ok)
        .build();
    if !hevc_ok {
        hevc.set_subtitle("This computer can't decode HEVC in hardware.");
    }
    hevc.connect_active_notify(|r| {
        let on = r.is_active();
        save(|s| s.prefer_hevc = on);
    });
    video.add(&hevc);
    let bitrate = adw::ComboRow::builder()
        .title("Bandwidth limit")
        .model(&gtk::StringList::new(&BITRATES.map(|(_, t)| t)))
        .selected(BITRATES.iter().position(|(v, _)| *v == settings.max_bitrate_kbps).unwrap_or(0) as u32)
        .build();
    bitrate.connect_selected_notify(|r| {
        let v = BITRATES.get(r.selected() as usize).map(|(v, _)| *v).unwrap_or(0);
        save(|s| s.max_bitrate_kbps = v);
    });
    video.add(&bitrate);
    advanced.add(&video);

    let network = adw::PreferencesGroup::builder()
        .description("Glide connects to the PC directly when the network allows it and uses the relay otherwise.")
        .build();
    let direct = adw::SwitchRow::builder().title("Allow direct connections").active(settings.allow_direct).build();
    direct.connect_active_notify(|r| {
        let on = r.is_active();
        save(|s| s.allow_direct = on);
    });
    network.add(&direct);
    let relay = adw::EntryRow::builder().title("Relay").text(&settings.relay).show_apply_button(true).build();
    relay.set_input_purpose(gtk::InputPurpose::Url);
    let d = dialog.downgrade();
    relay.connect_apply(move |r| {
        let v = r.text().trim().trim_end_matches('/').to_string();
        if !v.is_empty() && !(v.starts_with("https://") || v.starts_with("http://")) {
            r.add_css_class("error");
            if let Some(d) = d.upgrade() {
                d.add_toast(adw::Toast::new("The relay must be an http(s) address."));
            }
            return;
        }
        r.remove_css_class("error");
        save(|s| s.relay = v);
        app::poll_online();
    });
    network.add(&relay);
    advanced.add(&network);
    dialog.add(&advanced);

    // Sharing
    let sharing = SharingPage::new(&dialog);
    dialog.add(&sharing.page);

    if let Some(p) = page {
        dialog.set_visible_page_name(p);
    }
    dialog.connect_closed(|_| OPEN.with(|o| o.replace(None)).map(|_| ()).unwrap_or(()));
    OPEN.with(|o| o.replace(Some((dialog.clone(), sharing))));
    let parent = app.home.borrow().as_ref().map(|h| h.window.clone().upcast::<gtk::Widget>());
    let parent = parent.or_else(|| app.adw.active_window().map(|w| w.upcast()));
    dialog.present(parent.as_ref());
    Some(dialog)
}
