//! Add PC / Edit PC, with the Mac app's fields and wording.

use crate::app;
use crate::store::{self, ClipboardMode, Pc, Resolution, Sound};
use adw::prelude::*;
use gtk::glib;
use std::cell::Cell;
use std::rc::Rc;

pub fn add() -> Option<adw::Dialog> {
    show(Pc::new(""), true)
}

pub fn edit(id: &str) -> Option<adw::Dialog> {
    let pc = app::get().store.borrow().pc(id).cloned()?;
    show(pc, false)
}

const ID_HINT: &str = "The 9-digit ID shown in Glide on the PC.";
const RESIZE_ON: &str = "While you're connected, the PC gets a screen the size of the window and its own screen turns off.";
const RESIZE_OFF: &str = "The PC keeps its own resolution, scaled to fit the window.";

fn show(pc: Pc, is_new: bool) -> Option<adw::Dialog> {
    let app = app::get();
    let secret = if is_new { None } else { store::unlock_secret(&pc.id) };
    let had_secret = secret.is_some();

    let cancel = gtk::Button::with_label("Cancel");
    let save = gtk::Button::builder().label(if is_new { "Add" } else { "Save" }).css_classes(["suggested-action"]).build();
    let header = adw::HeaderBar::builder().show_start_title_buttons(false).show_end_title_buttons(false).build();
    header.pack_start(&cancel);
    header.pack_end(&save);

    let page = adw::PreferencesPage::new();
    let id_group = adw::PreferencesGroup::builder().description(ID_HINT).build();
    let id_row = adw::EntryRow::builder()
        .title("PC ID")
        .text(if is_new { String::new() } else { store::format_id(&pc.host_id) })
        .input_purpose(gtk::InputPurpose::Digits)
        .build();
    id_group.add(&id_row);
    page.add(&id_group);

    let sign_in_group = adw::PreferencesGroup::builder()
        .description("Your Windows PIN or password. Glide types it when the PC is locked. Kept only on this computer.")
        .build();
    let sign_in = adw::PasswordEntryRow::builder().title("Windows sign-in").build();
    if let Some(s) = &secret {
        sign_in.set_text(s);
    }
    sign_in_group.add(&sign_in);
    page.add(&sign_in_group);

    let general = adw::PreferencesGroup::builder().title("General").build();
    let name = adw::EntryRow::builder().title("Friendly name").text(&pc.friendly_name).build();
    let reconnect = adw::SwitchRow::builder().title("Reconnect if the connection is dropped").active(pc.reconnect).build();
    let swap = adw::SwitchRow::builder().title("Swap mouse buttons").active(pc.swap_mouse_buttons).build();
    general.add(&name);
    general.add(&reconnect);
    general.add(&swap);
    page.add(&general);

    let display = adw::PreferencesGroup::builder().title("Display").build();
    let full = adw::SwitchRow::builder().title("Start session in full screen").active(pc.start_full_screen).build();
    let fit = pc.resolution == Resolution::FitWindow;
    let resize = adw::SwitchRow::builder()
        .title("Update the session resolution on resize")
        .subtitle(if fit { RESIZE_ON } else { RESIZE_OFF })
        .active(fit)
        .build();
    resize.connect_active_notify(|r| r.set_subtitle(if r.is_active() { RESIZE_ON } else { RESIZE_OFF }));
    display.add(&full);
    display.add(&resize);
    page.add(&display);

    let devices = adw::PreferencesGroup::builder().title("Devices &amp; Audio").build();
    let clipboard = adw::ComboRow::builder()
        .title("Clipboard mode")
        .model(&gtk::StringList::new(&ClipboardMode::ALL.map(|m| m.title())))
        .selected(ClipboardMode::ALL.iter().position(|m| *m == pc.clipboard).unwrap_or(0) as u32)
        .build();
    let sound = adw::ComboRow::builder()
        .title("Play sound")
        .model(&gtk::StringList::new(&Sound::ALL.map(|s| s.title())))
        .selected(Sound::ALL.iter().position(|s| *s == pc.sound).unwrap_or(0) as u32)
        .build();
    devices.add(&clipboard);
    devices.add(&sound);
    page.add(&devices);

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&page));
    let dialog = adw::Dialog::builder()
        .title(if is_new { "Add PC" } else { "Edit PC" })
        .content_width(480)
        .content_height(680)
        .child(&toolbar)
        .build();
    dialog.set_default_widget(Some(&save));

    // The ID: nine digits; a hint when the PC is already in the list.
    let tried = Rc::new(Cell::new(false));
    let pc_id = pc.id.clone();
    let check = {
        let (id_row, id_group, save, tried) = (id_row.clone(), id_group.clone(), save.clone(), tried.clone());
        move || {
            let text = id_row.text();
            let valid = store::is_valid_id(&text);
            let app = app::get();
            let store = app.store.borrow();
            let duplicate = store.pcs.iter().find(|p| p.host_id == store::digits(&text) && p.id != pc_id);
            match duplicate {
                Some(d) if valid => id_group.set_description(Some(&format!("Already added as “{}”.", glib::markup_escape_text(&d.display_name())))),
                _ => id_group.set_description(Some(ID_HINT)),
            }
            if valid || !tried.get() {
                id_row.remove_css_class("error");
            } else {
                id_row.add_css_class("error");
            }
            save.set_sensitive(valid || !is_new);
            valid
        }
    };
    let check = Rc::new(check);
    check();
    let c = check.clone();
    id_row.connect_changed(move |_| {
        c();
    });

    let d = dialog.clone();
    cancel.connect_clicked(move |_| {
        d.close();
    });
    let d = dialog.clone();
    let id_entry = id_row.clone();
    let submit = Rc::new(move || {
        tried.set(true);
        if !check() {
            id_row.grab_focus();
            return;
        }
        let mut pc = pc.clone();
        let digits = store::digits(&id_row.text());
        if digits != pc.host_id {
            // A different PC: forget the pinned identity.
            pc.pinned_key = None;
            pc.host_name = String::new();
        }
        pc.host_id = digits;
        pc.friendly_name = name.text().trim().to_string();
        pc.reconnect = reconnect.is_active();
        pc.swap_mouse_buttons = swap.is_active();
        pc.start_full_screen = full.is_active();
        pc.resolution = if resize.is_active() { Resolution::FitWindow } else { Resolution::Keep };
        pc.clipboard = ClipboardMode::ALL.get(clipboard.selected() as usize).copied().unwrap_or_default();
        pc.sound = Sound::ALL.get(sound.selected() as usize).copied().unwrap_or_default();
        let secret = sign_in.text().to_string();
        sign_in.set_text("");
        {
            let app = app::get();
            let mut store = app.store.borrow_mut();
            if is_new {
                store.add(pc.clone());
            } else {
                let p = pc.clone();
                store.update(&pc.id, move |x| *x = p);
            }
        }
        if !secret.is_empty() || had_secret {
            store::set_unlock_secret(&pc.id, (!secret.is_empty()).then_some(secret.as_str()));
        }
        let app = app::get();
        if let Some(h) = app.home.borrow().as_ref() {
            h.refresh();
        }
        app::poll_online();
        d.close();
    });
    let s = submit.clone();
    save.connect_clicked(move |_| s());

    let parent = app.home.borrow().as_ref().map(|h| h.window.clone().upcast::<gtk::Widget>());
    let parent = parent.or_else(|| app.adw.active_window().map(|w| w.upcast()));
    dialog.present(parent.as_ref());
    if is_new {
        id_entry.grab_focus();
    }
    Some(dialog)
}
