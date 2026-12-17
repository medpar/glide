//! The widget that shows the PC's picture: at its exact pixels when it is
//! the window's size in device pixels (lined up on whole pixels, so text
//! stays sharp at any scale), otherwise scaled to fit. Its snapshot is a
//! single texture node, which `GtkGraphicsOffload` can hand straight to the
//! compositor.

use gtk::glib;
use gtk::graphene;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, gsk};
use std::cell::{Cell, RefCell};

/// What the frame on screen went through, for the timings.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameTimes {
    pub received_us: i64,
    pub decoded_us: i64,
    pub network_us: i64,
}

type ResizeFn = Box<dyn Fn(i32, i32)>;
type DrawnFn = Box<dyn Fn(FrameTimes, i64, i64)>;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct VideoView {
        pub texture: RefCell<Option<gdk::Texture>>,
        pub times: Cell<FrameTimes>,
        pub drawn: Cell<bool>,
        /// Where the picture is drawn, in widget coordinates.
        pub rect: Cell<(f64, f64, f64, f64)>,
        pub on_resize: RefCell<Option<ResizeFn>>,
        pub on_drawn: RefCell<Option<DrawnFn>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for VideoView {
        const NAME: &'static str = "GlideVideoView";
        type Type = super::VideoView;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for VideoView {
        fn constructed(&self) {
            self.parent_constructed();
            let obj = self.obj();
            obj.set_focusable(true);
            obj.set_hexpand(true);
            obj.set_vexpand(true);
        }
    }

    impl WidgetImpl for VideoView {
        fn measure(&self, _orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            (0, 0, -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            if let Some(f) = self.on_resize.borrow().as_ref() {
                f(width, height);
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            let Some(tex) = self.texture.borrow().clone() else { return };
            let (w, h) = (obj.width() as f64, obj.height() as f64);
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            let rect = super::place(&obj, (tex.width() as f64, tex.height() as f64), (w, h));
            self.rect.set(rect);
            let (x, y, rw, rh) = rect;
            let clip = x < -0.01 || y < -0.01 || x + rw > w + 0.01 || y + rh > h + 0.01;
            if clip {
                snapshot.push_clip(&graphene::Rect::new(0.0, 0.0, w as f32, h as f32));
            }
            snapshot.append_texture(&tex, &graphene::Rect::new(x as f32, y as f32, rw as f32, rh as f32));
            if clip {
                snapshot.pop();
            }
            if !self.drawn.replace(true) {
                if let Some(f) = self.on_drawn.borrow().as_ref() {
                    let counter = obj.frame_clock().map(|c| c.frame_counter()).unwrap_or(-1);
                    f(self.times.get(), glib::monotonic_time(), counter);
                }
            }
        }
    }
}

glib::wrapper! {
    pub struct VideoView(ObjectSubclass<imp::VideoView>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Default for VideoView {
    fn default() -> Self {
        glib::Object::new()
    }
}

/// The scale of the window's surface (1.25 on a 125 % screen).
pub fn surface_scale(w: &impl IsA<gtk::Widget>) -> f64 {
    w.native().and_then(|n| n.surface()).map(|s| s.scale()).filter(|s| *s > 0.0).unwrap_or(1.0)
}

/// Where a `tex`-sized picture goes in a `size` widget: 1:1 on whole device
/// pixels when it nearly fills it, else scaled to fit.
fn place(widget: &VideoView, tex: (f64, f64), size: (f64, f64)) -> (f64, f64, f64, f64) {
    let (tw, th) = tex;
    let (w, h) = size;
    let scale = surface_scale(widget);
    if (tw - w * scale).abs() <= 2.0 && (th - h * scale).abs() <= 2.0 {
        let (lw, lh) = (tw / scale, th / scale);
        // The widget's origin on the surface, so the picture lands on whole pixels.
        let (ox, oy) = widget
            .native()
            .and_then(|n| {
                let p = widget.compute_point(&n, &graphene::Point::new(0.0, 0.0))?;
                let (sx, sy) = n.surface_transform();
                Some((p.x() as f64 + sx, p.y() as f64 + sy))
            })
            .unwrap_or((0.0, 0.0));
        let x = ((ox + (w - lw) / 2.0) * scale).round() / scale - ox;
        let y = ((oy + (h - lh) / 2.0) * scale).round() / scale - oy;
        (x, y, lw, lh)
    } else {
        let f = (w / tw).min(h / th);
        let (lw, lh) = (tw * f, th * f);
        ((w - lw) / 2.0, (h - lh) / 2.0, lw, lh)
    }
}

impl VideoView {
    pub fn set_texture(&self, tex: gdk::Texture, times: FrameTimes) {
        let imp = self.imp();
        imp.texture.replace(Some(tex));
        imp.times.set(times);
        imp.drawn.set(false);
        self.queue_draw();
    }

    pub fn texture(&self) -> Option<gdk::Texture> {
        self.imp().texture.borrow().clone()
    }

    pub fn clear(&self) {
        self.imp().texture.replace(None);
        self.queue_draw();
    }

    pub fn connect_resized(&self, f: impl Fn(i32, i32) + 'static) {
        self.imp().on_resize.replace(Some(Box::new(f)));
    }

    /// Called the first time each frame is drawn: its times, when, and the frame clock's counter.
    pub fn connect_drawn(&self, f: impl Fn(FrameTimes, i64, i64) + 'static) {
        self.imp().on_drawn.replace(Some(Box::new(f)));
    }

    /// Widget coordinates → 0…65535 on the PC's screen.
    pub fn to_remote(&self, x: f64, y: f64) -> (u16, u16) {
        let (rx, ry, rw, rh) = self.imp().rect.get();
        if rw <= 0.0 || rh <= 0.0 {
            let (w, h) = (self.width().max(1) as f64, self.height().max(1) as f64);
            return (((x / w).clamp(0.0, 1.0) * 65535.0) as u16, ((y / h).clamp(0.0, 1.0) * 65535.0) as u16);
        }
        let nx = ((x - rx) / rw).clamp(0.0, 1.0);
        let ny = ((y - ry) / rh).clamp(0.0, 1.0);
        ((nx * 65535.0).round() as u16, (ny * 65535.0).round() as u16)
    }

    /// Logical pixels on this screen per pixel of the PC's picture.
    pub fn picture_scale(&self) -> f64 {
        let (_, _, rw, _) = self.imp().rect.get();
        match self.texture() {
            Some(t) if rw > 0.0 && t.width() > 0 => rw / t.width() as f64,
            _ => 1.0 / surface_scale(self),
        }
    }

    /// Where a surface-relative event position is in this widget.
    pub fn from_surface(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        let native = self.native()?;
        let (sx, sy) = native.surface_transform();
        let p = native.compute_point(self, &graphene::Point::new((x - sx) as f32, (y - sy) as f32))?;
        Some((p.x() as f64, p.y() as f64))
    }

    /// A downscaled picture of the screen, for the PC's thumbnail.
    pub fn thumbnail(&self, max_width: u32) -> Option<gdk::Texture> {
        let tex = self.texture()?;
        let (w, h) = (tex.width().max(1) as f32, tex.height().max(1) as f32);
        let f = (max_width as f32 / w).min(1.0);
        let (tw, th) = ((w * f).round(), (h * f).round());
        let snapshot = gtk::Snapshot::new();
        snapshot.append_scaled_texture(&tex, gsk::ScalingFilter::Trilinear, &graphene::Rect::new(0.0, 0.0, tw, th));
        let node = snapshot.to_node()?;
        let renderer = self.native()?.renderer()?;
        Some(renderer.render_texture(&node, Some(&graphene::Rect::new(0.0, 0.0, tw, th))))
    }
}
