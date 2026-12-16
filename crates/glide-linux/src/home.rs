//! The main window: the saved PCs as tiles, as in the Mac app and Windows
//! App, in GNOME's idiom.

use crate::app;
use crate::store::{self, Pc};
use adw::prelude::*;
use gtk::{gdk, gio, glib};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub struct Home {
    pub window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    stack: gtk::Stack,
    favorites_title: gtk::Label,
    favorites: gtk::FlowBox,
    saved_title: gtk::Label,
    saved: gtk::FlowBox,
    search_bar: gtk::SearchBar,
    search: gtk::SearchEntry,
    no_results: adw::StatusPage,
    tiles: RefCell<Vec<Tile>>,
    sort_recent: Cell<bool>,
}

struct Tile {
    pc_id: String,
    status: gtk::Label,
    dot: gtk::Box,
}

enum Status {
    Unknown,
    Online,
    Offline,
    Connected,
}

fn status_of(pc: &Pc) -> Status {
    if crate::session::find(&pc.id).is_some_and(|s| s.is_connected()) {
        return Status::Connected;
    }
    match app::get().online.borrow().get(&pc.host_id) {
        Some(true) => Status::Online,
        Some(false) => Status::Offline,
        None => Status::Unknown,
    }
}

/// As Windows App words it under a PC's name.
pub fn last_connected(pc: &Pc) -> String {
    match pc.last_connected {
        Some(t) => format!("Last connected {}", store::relative_time(t, store::now_unix())),
        None => "Never connected".into(),
    }
}

fn section_title(text: &str) -> gtk::Label {
    let l = gtk::Label::builder().label(text).xalign(0.0).margin_bottom(2).build();
    l.add_css_class("section-title");
    l.add_css_class("heading");
    l
}

fn flowbox() -> gtk::FlowBox {
    gtk::FlowBox::builder()
        .homogeneous(true)
        .min_children_per_line(1)
        .max_children_per_line(6)
        .column_spacing(20)
        .row_spacing(20)
        .selection_mode(gtk::SelectionMode::None)
        .activate_on_single_click(true)
        .valign(gtk::Align::Start)
        .build()
}

impl Home {
    pub fn new(application: &adw::Application) -> Rc<Home> {
        let window = adw::ApplicationWindow::builder()
            .application(application)
            .title("Glide")
            .default_width(980)
            .default_height(640)
            .width_request(360)
            .height_request(320)
            .build();
        // Test runs: tall enough that dialogs show all their rows in screenshots.
        if app::get().test.as_ref().is_some_and(|t| t.shots.is_some()) {
            window.set_default_size(980, 820);
        }

        let header = adw::HeaderBar::new();
        let add = gtk::Button::builder().icon_name("list-add-symbolic").tooltip_text("Add PC").action_name("app.add-pc").build();
        header.pack_start(&add);
        let menu = gio::Menu::new();
        let sort = gio::Menu::new();
        sort.append(Some("Device Name"), Some("win.sort::name"));
        sort.append(Some("Time Last Connected"), Some("win.sort::recent"));
        menu.append_section(Some("Sort By"), &sort);
        let general = gio::Menu::new();
        general.append(Some("Preferences"), Some("app.preferences"));
        general.append(Some("About Glide"), Some("app.about"));
        menu.append_section(None, &general);
        let menu_button = gtk::MenuButton::builder().icon_name("open-menu-symbolic").tooltip_text("Main Menu").menu_model(&menu).primary(true).build();
        header.pack_end(&menu_button);
        let search_button = gtk::ToggleButton::builder().icon_name("system-search-symbolic").tooltip_text("Search").build();
        header.pack_end(&search_button);

        let search = gtk::SearchEntry::builder().placeholder_text("Search").hexpand(true).build();
        let clamp = adw::Clamp::builder().maximum_size(400).child(&search).build();
        let search_bar = gtk::SearchBar::builder().child(&clamp).build();
        search_bar.connect_entry(&search);
        search_bar.set_key_capture_widget(Some(&window));
        search_button.bind_property("active", &search_bar, "search-mode-enabled").bidirectional().build();

        let favorites_title = section_title("Favorites");
        let favorites = flowbox();
        let saved_title = section_title("Saved Devices");
        let saved = flowbox();
        let list = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(14)
            .margin_start(24)
            .margin_end(24)
            .margin_top(18)
            .margin_bottom(24)
            .build();
        list.append(&favorites_title);
        list.append(&favorites);
        list.append(&saved_title);
        list.append(&saved);
        let scroller = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).child(&list).vexpand(true).build();

        let add_button = gtk::Button::builder()
            .label("Add PC")
            .halign(gtk::Align::Center)
            .action_name("app.add-pc")
            .css_classes(["pill", "suggested-action"])
            .build();
        let empty = adw::StatusPage::builder()
            .icon_name("computer-symbolic")
            .title("No Devices")
            .description("Add a PC with the 9-digit ID that Glide shows on it.")
            .child(&add_button)
            .build();
        let no_results = adw::StatusPage::builder()
            .icon_name("edit-find-symbolic")
            .title("No Results")
            .description("Check the spelling or try a new search.")
            .build();

        let stack = gtk::Stack::new();
        stack.add_named(&scroller, Some("grid"));
        stack.add_named(&empty, Some("empty"));
        stack.add_named(&no_results, Some("no-results"));

        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.append(&search_bar);
        body.append(&stack);
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&body));
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&toasts));
        window.set_content(Some(&toolbar));

        let home = Rc::new(Home {
            window,
            toasts,
            stack,
            favorites_title,
            favorites,
            saved_title,
            saved,
            search_bar,
            search,
            no_results,
            tiles: RefCell::new(Vec::new()),
            sort_recent: Cell::new(false),
        });
        home.setup_actions();
        for fb in [&home.favorites, &home.saved] {
            fb.connect_child_activated(|_, child| {
                crate::session::open(&child.widget_name());
            });
        }
        let weak = Rc::downgrade(&home);
        home.search.connect_search_changed(move |_| {
            if let Some(h) = weak.upgrade() {
                h.refresh();
            }
        });
        home.window.connect_close_request(|w| {
            // Open sessions keep the app running; the list comes back from the launcher.
            if crate::session::open_count() > 0 {
                w.set_visible(false);
                return glib::Propagation::Stop;
            }
            app::get().home.replace(None);
            glib::Propagation::Proceed
        });
        home.refresh();
        // "Last connected …" moves on with time.
        let weak = Rc::downgrade(&home);
        glib::timeout_add_seconds_local(60, move || match weak.upgrade() {
            Some(h) => {
                h.refresh_status();
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
        home
    }

    fn setup_actions(self: &Rc<Self>) {
        let w = &self.window;
        let with_pc = |name: &str, f: fn(&Rc<Home>, Pc)| {
            let a = gio::SimpleAction::new(name, Some(glib::VariantTy::STRING));
            let weak = Rc::downgrade(self);
            a.connect_activate(move |_, v| {
                let (Some(h), Some(id)) = (weak.upgrade(), v.and_then(|v| v.get::<String>())) else { return };
                let pc = app::get().store.borrow().pc(&id).cloned();
                if let Some(pc) = pc {
                    f(&h, pc);
                }
            });
            w.add_action(&a);
        };
        with_pc("connect", |_, pc| {
            crate::session::open(&pc.id);
        });
        with_pc("wake", |h, pc| {
            crate::wake::wake(&pc.wake);
            h.toasts.add_toast(adw::Toast::new(&format!("Waking “{}”…", pc.display_name())));
            glib::timeout_add_seconds_local_once(20, app::poll_online);
        });
        with_pc("edit", |_, pc| {
            crate::editor::edit(&pc.id);
        });
        with_pc("favorite", |h, pc| {
            app::get().store.borrow_mut().update(&pc.id, |p| p.favorite = !p.favorite);
            h.refresh();
        });
        with_pc("duplicate", |h, pc| {
            let mut copy = pc.clone();
            copy.id = store::new_uuid();
            copy.friendly_name = format!("{} copy", pc.display_name());
            copy.favorite = false;
            copy.last_connected = None;
            copy.display = None;
            if let Some(secret) = store::unlock_secret(&pc.id) {
                store::set_unlock_secret(&copy.id, Some(&secret));
            }
            app::get().store.borrow_mut().add(copy);
            h.refresh();
        });
        with_pc("copy-id", |h, pc| {
            if let Some(d) = gdk::Display::default() {
                d.clipboard().set_text(&pc.host_id);
                h.toasts.add_toast(adw::Toast::new("ID copied"));
            }
        });
        with_pc("delete", |h, pc| h.confirm_delete(pc));

        let sort = gio::SimpleAction::new_stateful("sort", Some(glib::VariantTy::STRING), &"name".to_variant());
        let weak = Rc::downgrade(self);
        sort.connect_activate(move |a, v| {
            let (Some(h), Some(v)) = (weak.upgrade(), v) else { return };
            a.set_state(v);
            h.sort_recent.set(v.get::<String>().as_deref() == Some("recent"));
            h.refresh();
        });
        w.add_action(&sort);

        let search = gio::SimpleAction::new("search", None);
        let weak = Rc::downgrade(self);
        search.connect_activate(move |_, _| {
            if let Some(h) = weak.upgrade() {
                h.search_bar.set_search_mode(true);
                h.search.grab_focus();
            }
        });
        w.add_action(&search);
    }

    fn confirm_delete(self: &Rc<Self>, pc: Pc) {
        let dialog = adw::AlertDialog::new(
            Some(&format!("Delete “{}”?", pc.display_name())),
            Some("Its settings are removed from this computer. You can add it again with its ID."),
        );
        dialog.add_responses(&[("cancel", "Cancel"), ("delete", "Delete")]);
        dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let weak = Rc::downgrade(self);
        dialog.connect_response(None, move |_, r| {
            if r != "delete" {
                return;
            }
            if let Some(s) = crate::session::find(&pc.id) {
                s.window.close();
            }
            app::get().store.borrow_mut().remove(&pc.id);
            if let Some(h) = weak.upgrade() {
                h.refresh();
            }
        });
        dialog.present(Some(&self.window));
    }

    fn menu(pc: &Pc) -> gio::Menu {
        let item = |label: &str, action: &str| {
            let i = gio::MenuItem::new(Some(label), None);
            i.set_action_and_target_value(Some(action), Some(&pc.id.to_variant()));
            i
        };
        let menu = gio::Menu::new();
        let s1 = gio::Menu::new();
        s1.append_item(&item("Connect", "win.connect"));
        if !pc.wake.is_empty() {
            s1.append_item(&item("Wake", "win.wake"));
        }
        s1.append_item(&item("Edit…", "win.edit"));
        menu.append_section(None, &s1);
        let s2 = gio::Menu::new();
        s2.append_item(&item(if pc.favorite { "Unpin from Favorites" } else { "Pin to Favorites" }, "win.favorite"));
        s2.append_item(&item("Duplicate", "win.duplicate"));
        s2.append_item(&item("Copy ID", "win.copy-id"));
        menu.append_section(None, &s2);
        let s3 = gio::Menu::new();
        s3.append_item(&item("Delete…", "win.delete"));
        menu.append_section(None, &s3);
        menu
    }

    fn tile(&self, pc: &Pc, show_thumbnails: bool) -> (gtk::FlowBoxChild, Tile) {
        let thumbnail = show_thumbnails
            .then(|| gdk::Texture::from_filename(store::thumbnail_path(&pc.id)).ok())
            .flatten();
        let picture: gtk::Widget = match thumbnail {
            Some(t) => gtk::Picture::builder().paintable(&t).content_fit(gtk::ContentFit::Cover).can_shrink(true).build().upcast(),
            None => {
                let b = gtk::Box::builder().css_classes(["pc-tile-placeholder"]).build();
                let icon = gtk::Image::builder().icon_name("computer-symbolic").pixel_size(32).hexpand(true).halign(gtk::Align::Center).valign(gtk::Align::Center).build();
                b.append(&icon);
                b.upcast()
            }
        };
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&picture));
        overlay.add_css_class("pc-tile");
        overlay.set_overflow(gtk::Overflow::Hidden);
        let shade = gtk::Box::builder().css_classes(["pc-tile-shade"]).can_target(false).build();
        overlay.add_overlay(&shade);

        let name = gtk::Label::builder()
            .label(pc.display_name())
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["pc-tile-name"])
            .build();
        let dot = gtk::Box::builder().css_classes(["pc-dot"]).valign(gtk::Align::Center).build();
        let status = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["pc-tile-status"]).build();
        let row = gtk::Box::builder().spacing(5).build();
        row.append(&dot);
        row.append(&status);
        let text = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .valign(gtk::Align::End)
            .margin_start(11)
            .margin_end(11)
            .margin_bottom(9)
            .can_target(false)
            .build();
        text.append(&name);
        text.append(&row);
        overlay.add_overlay(&text);

        let menu = Home::menu(pc);
        let more = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text("More")
            .menu_model(&menu)
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .margin_top(8)
            .margin_end(8)
            .css_classes(["pc-tile-more"])
            .build();
        more.update_property(&[gtk::accessible::Property::Label("More actions")]);
        overlay.add_overlay(&more);
        // A right click opens the same menu.
        let click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
        let m = more.clone();
        click.connect_pressed(move |g, _, _, _| {
            g.set_state(gtk::EventSequenceState::Claimed);
            m.popup();
        });
        overlay.add_controller(click);
        let press = gtk::GestureLongPress::new();
        let m = more.clone();
        press.connect_pressed(move |_, _, _| m.popup());
        overlay.add_controller(press);

        let tile = Ratio::default();
        overlay.set_parent(&tile);
        let child = gtk::FlowBoxChild::new();
        child.set_child(Some(&tile));
        child.set_widget_name(&pc.id);
        child.add_css_class("pc-tile-child");
        child.update_property(&[gtk::accessible::Property::Label(&pc.display_name())]);
        let tile = Tile { pc_id: pc.id.clone(), status, dot };
        (child, tile)
    }

    /// Rebuilds the grid from the saved PCs.
    pub fn refresh(&self) {
        let app = app::get();
        let store = app.store.borrow();
        let show_thumbnails = store.settings.show_thumbnails;
        let q = self.search.text().trim().to_lowercase();
        let digits = store::digits(&q);
        let mut list: Vec<&Pc> = store
            .pcs
            .iter()
            .filter(|p| {
                q.is_empty()
                    || p.display_name().to_lowercase().contains(&q)
                    || p.host_name.to_lowercase().contains(&q)
                    || (!digits.is_empty() && p.host_id.contains(&digits))
            })
            .collect();
        let by_name = |a: &&Pc, b: &&Pc| a.display_name().to_lowercase().cmp(&b.display_name().to_lowercase());
        if self.sort_recent.get() {
            list.sort_by(|a, b| b.last_connected.unwrap_or(i64::MIN).cmp(&a.last_connected.unwrap_or(i64::MIN)).then_with(|| by_name(a, b)));
        } else {
            list.sort_by(by_name);
        }
        for fb in [&self.favorites, &self.saved] {
            fb.remove_all();
        }
        let mut tiles = Vec::new();
        let (mut favs, mut others) = (0, 0);
        for pc in &list {
            let (child, tile) = self.tile(pc, show_thumbnails);
            if pc.favorite {
                self.favorites.append(&child);
                favs += 1;
            } else {
                self.saved.append(&child);
                others += 1;
            }
            tiles.push(tile);
        }
        self.favorites_title.set_visible(favs > 0);
        self.favorites.set_visible(favs > 0);
        self.saved_title.set_visible(others > 0);
        self.saved.set_visible(others > 0);
        let page = if store.pcs.is_empty() {
            "empty"
        } else if list.is_empty() {
            self.no_results.set_title(&format!("No Results for “{}”", self.search.text().trim()));
            "no-results"
        } else {
            "grid"
        };
        self.stack.set_visible_child_name(page);
        drop(store);
        self.tiles.replace(tiles);
        self.refresh_status();
    }

    /// Updates the line under each PC's name.
    pub fn refresh_status(&self) {
        let app = app::get();
        let store = app.store.borrow();
        for t in self.tiles.borrow().iter() {
            let Some(pc) = store.pc(&t.pc_id) else { continue };
            let status = status_of(pc);
            let text = match status {
                Status::Connected => "Connected".to_string(),
                Status::Online => "Ready to connect".to_string(),
                Status::Offline => "Offline".to_string(),
                Status::Unknown => last_connected(pc),
            };
            t.status.set_label(&text);
            t.dot.set_visible(matches!(status, Status::Online | Status::Connected));
            if matches!(status, Status::Connected) {
                t.dot.add_css_class("connected");
            } else {
                t.dot.remove_css_class("connected");
            }
        }
    }
}

// MARK: - A 16:10 box for the tiles

mod ratio {
    use gtk::glib;
    use gtk::prelude::*;
    use gtk::subclass::prelude::*;

    #[derive(Default)]
    pub struct Ratio;

    #[glib::object_subclass]
    impl ObjectSubclass for Ratio {
        const NAME: &'static str = "GlideTileRatio";
        type Type = super::Ratio;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for Ratio {
        fn dispose(&self) {
            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
        }
    }

    impl WidgetImpl for Ratio {
        fn request_mode(&self) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::HeightForWidth
        }

        fn measure(&self, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            let child = self.obj().first_child();
            match orientation {
                gtk::Orientation::Horizontal => {
                    let min = child.map(|c| c.measure(orientation, -1).0).unwrap_or(0).max(200);
                    (min, min.max(280), -1, -1)
                }
                _ => {
                    let w = if for_size > 0 { for_size } else { 280 };
                    let min = child.map(|c| c.measure(orientation, w).0).unwrap_or(0);
                    let h = ((w as f64 / 1.6).round() as i32).max(min);
                    (h, h, -1, -1)
                }
            }
        }

        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            if let Some(child) = self.obj().first_child() {
                child.allocate(width, height, baseline, None);
            }
        }
    }
}

glib::wrapper! {
    /// Keeps a tile at 16:10 whatever width the grid gives it.
    pub struct Ratio(ObjectSubclass<ratio::Ratio>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Default for Ratio {
    fn default() -> Self {
        glib::Object::new()
    }
}
