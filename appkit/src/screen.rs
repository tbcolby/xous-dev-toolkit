//! Drawing helpers on top of GAM.
//!
//! What this module deliberately avoids:
//! * `TextView::invert` — GAM ignores it for app canvases (trust level), so
//!   "white text on a black bar" renders as a blank black bar. Selection is
//!   shown with a border and a `▸` marker instead.
//! * `gam.clear()`, `draw_textview`, `graphics_server::*` — none of these are
//!   app APIs. Everything here goes through `gam::Gam` and `gam::menu::*`.
//! * Hard-coded 336x536 — the size comes from `get_canvas_bounds`.
//!
//! Drawing is buffered by GAM; call [`Screen::flush`] once per frame.
//!
//! # Speed
//!
//! Xous paints rectangles a pixel at a time, about 1 µs each on a Precursor:
//! `clear` takes 180 ms, and a text wipes its whole box first. Call
//! [`Screen::buffered`] once at the start and keep drawing whole frames: `flush`
//! then sends only what changed. In return the app must call
//! [`Screen::invalidate`] whenever GAM asks for a redraw or gives it back the
//! focus, because something else has been on the screen.

use core::cell::{Cell, RefCell};
use core::fmt::Write;

use gam::menu::*;
use gam::GlyphStyle;

use precursor_appkit_core::scene::{Paint, Rect, Scene};

use crate::layout::{rows_that_fit, ListState};

/// Horizontal padding used by the helpers.
pub const MARGIN: isize = 6;

/// A text as asked for. Equal ones look the same.
#[derive(Clone, PartialEq)]
struct Words {
    place: Place,
    style: GlyphStyle,
    text: String,
}

#[derive(Clone, Copy, PartialEq)]
enum Place {
    /// Wrapped, from the top left of a box.
    Box(Rect),
    /// Each block centred at the top of a box.
    Centre(Rect),
    /// Ending at `x`, no wider than `width`.
    Right { x: isize, y: isize, width: u16 },
}

fn rect(tl: Point, br: Point) -> Rect { Rect::new(tl.x as i32, tl.y as i32, br.x as i32, br.y as i32) }

fn corners(r: Rect) -> (Point, Point) {
    (Point::new(r.x0 as isize, r.y0 as isize), Point::new(r.x1 as isize, r.y1 as isize))
}

impl Words {
    fn view(&self, gid: Gid, clear: bool) -> TextView {
        let bounds = match self.place {
            Place::Box(r) => TextBounds::BoundingBox(Rectangle::new(corners(r).0, corners(r).1)),
            Place::Centre(r) => TextBounds::CenteredTop(Rectangle::new(corners(r).0, corners(r).1)),
            Place::Right { x, y, width } => TextBounds::GrowableFromTr(Point::new(x, y), width),
        };
        let mut tv = TextView::new(gid, bounds);
        tv.style = self.style;
        tv.clear_area = clear;
        tv.draw_border = false;
        tv.ellipsis = matches!(self.place, Place::Right { .. });
        tv.margin = Point::new(0, 0);
        write!(tv.text, "{}", self.text).ok();
        tv
    }
}

/// Sends drawing to GAM, up to 32 shapes to a message.
struct Pen<'a> {
    gam: &'a gam::Gam,
    gid: Gid,
    list: gam::GamObjectList,
    waiting: bool,
}

impl<'a> Pen<'a> {
    fn new(gam: &'a gam::Gam, gid: Gid) -> Self { Self { gam, gid, list: gam::GamObjectList::new(gid), waiting: false } }

    fn add(&mut self, obj: gam::GamObjectType) {
        if let Err(obj) = self.list.push(obj) {
            self.send();
            self.list.push(obj).ok();
        }
        self.waiting = true;
    }

    fn send(&mut self) {
        if core::mem::take(&mut self.waiting) {
            let list = core::mem::replace(&mut self.list, gam::GamObjectList::new(self.gid));
            self.gam.draw_list(list).ok();
        }
    }
}

impl Paint<Words> for Pen<'_> {
    fn rect(&mut self, r: Rect, dark: bool) {
        let c = if dark { PixelColor::Dark } else { PixelColor::Light };
        let (tl, br) = corners(r);
        self.add(gam::GamObjectType::Rect(Rectangle::new_with_style(tl, br, DrawStyle::new(c, c, 0))));
    }

    fn line(&mut self, a: (i32, i32), b: (i32, i32)) {
        let (a, b) = corners(Rect::new(a.0, a.1, b.0, b.1));
        let style = DrawStyle::new(PixelColor::Dark, PixelColor::Dark, 1);
        self.add(gam::GamObjectType::Line(Line::new_with_style(a, b, style)));
    }

    fn text(&mut self, what: &Words, clear: bool) {
        self.send();
        self.gam.post_textview(&mut what.view(self.gid, clear)).ok();
    }
}

/// Redraws once more when drawing has settled. The limit on redraws is shared by
/// everything on the device, so one by the status bar during our drawing shows
/// half a frame and then has GAM drop ours: the other half would wait for the
/// status bar's next one, up to a second later. The extra redraw sends only
/// what is not on the glass yet, which is usually nothing.
struct Settle {
    #[cfg(not(target_family = "wasm"))]
    shared: std::sync::Arc<Shared>,
    #[cfg(not(target_family = "wasm"))]
    wake: Option<xous::CID>,
}

#[cfg(not(target_family = "wasm"))]
#[derive(Default)]
struct Shared {
    frames: std::sync::atomic::AtomicU32,
    waiting: std::sync::atomic::AtomicBool,
}

#[cfg(target_family = "wasm")]
impl Settle {
    fn new() -> Self { Self {} }

    fn flushed(&self) {}
}

#[cfg(not(target_family = "wasm"))]
impl Settle {
    fn new() -> Self {
        let shared = std::sync::Arc::new(Shared::default());
        // Without the helper everything works, only now and then a little late.
        let wake = xous::create_server().ok().and_then(|sid| {
            let cid = xous::connect(sid).ok()?;
            let theirs = shared.clone();
            std::thread::Builder::new().spawn(move || follow_up(sid, &theirs)).ok()?;
            Some(cid)
        });
        Self { shared, wake }
    }

    fn flushed(&self) {
        use std::sync::atomic::Ordering::SeqCst;
        self.shared.frames.fetch_add(1, SeqCst);
        // One message at a time, so that a fast animation can't fill the queue.
        if let Some(cid) = self.wake {
            if !self.shared.waiting.swap(true, SeqCst) {
                xous::try_send_message(cid, xous::Message::new_scalar(0, 0, 0, 0, 0)).ok();
            }
        }
    }
}

#[cfg(not(target_family = "wasm"))]
fn follow_up(sid: xous::SID, shared: &Shared) {
    use std::sync::atomic::Ordering::SeqCst;
    let (Ok(xns), Ok(tt)) = (xous_names::XousNames::new(), ticktimer_server::Ticktimer::new()) else { return };
    let Ok(gam) = gam::Gam::new(&xns) else { return };
    while xous::receive_message(sid).is_ok() {
        loop {
            let frame = shared.frames.load(SeqCst);
            tt.sleep_ms(gam::RATE_LIMIT_MS + 7).ok();
            // Cleared before the last look, so a flush from here on asks again.
            shared.waiting.store(false, SeqCst);
            if shared.frames.load(SeqCst) == frame {
                break;
            }
            shared.waiting.store(true, SeqCst);
        }
        gam.redraw().ok();
    }
}

pub struct Screen {
    gam: gam::Gam,
    gid: Gid,
    size: Point,
    /// `None`: every call goes straight to GAM.
    scene: Option<RefCell<Scene<Words>>>,
    tt: ticktimer_server::Ticktimer,
    flushed_ms: Cell<u64>,
    settle: Settle,
}

impl Screen {
    pub fn new(gam: gam::Gam, gid: Gid) -> Self {
        let size = gam.get_canvas_bounds(gid).expect("couldn't get canvas bounds");
        let tt = ticktimer_server::Ticktimer::new().expect("couldn't connect to ticktimer");
        Self { gam, gid, size, scene: None, tt, flushed_ms: Cell::new(0), settle: Settle::new() }
    }

    /// Remember what is on the screen, so that [`flush`](Self::flush) sends only
    /// what changed since the last one. Use it as `reg.screen.buffered()` before
    /// handing the screen to the app, and call [`invalidate`](Self::invalidate) on
    /// every redraw request and focus change from GAM. Draw only through this type
    /// from then on, not through [`gam`](Self::gam). Takes about 120 KB of memory.
    pub fn buffered(mut self) -> Self {
        if cfg!(target_family = "wasm") {
            return self; // in a web page painting costs nothing
        }
        self.scene = Some(RefCell::new(Scene::new(self.size.x as i32, self.size.y as i32)));
        self
    }

    /// Something else may have been on the screen: the next flush paints all of it.
    pub fn invalidate(&self) { self.scene(|s| s.invalidate()); }

    /// Run `f` on the remembered screen, if there is one.
    fn scene<R>(&self, f: impl FnOnce(&mut Scene<Words>) -> R) -> Option<R> {
        self.scene.as_ref().map(|s| f(&mut s.borrow_mut()))
    }

    /// GAM itself, for what this type doesn't cover. Don't draw with it on a
    /// [`buffered`](Self::buffered) screen: the next flush wouldn't know.
    pub fn gam(&self) -> &gam::Gam { &self.gam }

    pub fn gid(&self) -> Gid { self.gid }

    /// Canvas size in pixels (width = 336 on Precursor; height is less than 536).
    pub fn size(&self) -> Point { self.size }

    /// Re-query the canvas size. Call on redraw after a focus change.
    pub fn refresh_size(&mut self) {
        if let Ok(s) = self.gam.get_canvas_bounds(self.gid) {
            if s != self.size && self.scene.is_some() {
                self.scene = Some(RefCell::new(Scene::new(s.x as i32, s.y as i32)));
            }
            self.size = s;
        }
    }

    /// Height of one line of text in `style`, in pixels.
    pub fn line_height(&self, style: GlyphStyle) -> isize {
        self.gam.glyph_height_hint(style).map(|h| h as isize).unwrap_or(16) + 4
    }

    /// Fill the whole canvas with white.
    pub fn clear(&self) {
        if self.scene(|s| s.clear()).is_none() {
            self.fill(Point::new(0, 0), self.size, PixelColor::Light);
        }
    }

    /// Fill a rectangle.
    pub fn fill(&self, tl: Point, br: Point, color: PixelColor) {
        if self.scene(|s| s.fill(rect(tl, br), color == PixelColor::Dark)).is_some() {
            return;
        }
        let style = DrawStyle { fill_color: Some(color), stroke_color: None, stroke_width: 0 };
        self.gam.draw_rectangle(self.gid, Rectangle::new_with_style(tl, br, style)).ok();
    }

    /// Outline a rectangle. Never fills: `list` draws it over the row's text.
    pub fn frame(&self, tl: Point, br: Point, width: isize) {
        if self.scene(|s| s.frame(rect(tl, br), width as i32, true)).is_some() {
            return;
        }
        let style = DrawStyle { fill_color: None, stroke_color: Some(PixelColor::Dark), stroke_width: width };
        self.gam.draw_rectangle(self.gid, Rectangle::new_with_style(tl, br, style)).ok();
    }

    pub fn line(&self, a: Point, b: Point) {
        let r = rect(a, b);
        if self.scene(|s| s.line((r.x0, r.y0), (r.x1, r.y1))).is_some() {
            return;
        }
        let style = DrawStyle::new(PixelColor::Dark, PixelColor::Dark, 1);
        self.gam.draw_line(self.gid, Line::new_with_style(a, b, style)).ok();
    }

    /// Set or clear one pixel (as a 1x1 rectangle). For many pixels, build a
    /// `GamObjectList` and call `gam().draw_list` instead.
    pub fn pixel(&self, p: Point, on: bool) {
        let c = if on { PixelColor::Dark } else { PixelColor::Light };
        self.fill(p, p, c);
    }

    /// Write `words`, now or at the next flush. Returns the height the text used.
    fn write(&self, words: Words) -> isize {
        let whole = match words.place {
            Place::Box(r) | Place::Centre(r) => r,
            Place::Right { x, y, width } => {
                Rect::new(x as i32 - width as i32, y as i32, x as i32, self.size.y as i32 - 1)
            }
        };
        // `bounds_computed` is no use for the height: for a `BoundingBox` GAM hands
        // back the whole box, however short the text. The cursor is where it ended.
        let used = |tv: &TextView| {
            tv.bounds_computed?;
            Some((tv.cursor.pt.x, tv.cursor.pt.y, tv.cursor.line_height as isize))
        };
        let room = (whole.y1 - whole.y0) as isize;
        let Some(scene) = &self.scene else {
            let mut tv = words.view(self.gid, true);
            self.gam.post_textview(&mut tv).ok();
            return used(&tv).map_or(room, |(_, y, h)| (y + h).min(room));
        };
        let known = scene.borrow().find_text(&words);
        let ink = known.unwrap_or_else(|| {
            let mut tv = words.view(self.gid, false);
            self.gam.bounds_compute_textview(&mut tv).ok();
            // Text that ran out of room leaves the cursor back at the left edge.
            let cut = tv.overflow == Some(true);
            let (x, y, h) = used(&tv).filter(|_| !cut).unwrap_or((0, 1, room));
            let mut r = Rect { y1: whole.y0 + (y + h).min(room + 1) as i32 - 1, ..whole };
            if y == 0 {
                // One line: no letters past the cursor.
                match words.place {
                    Place::Box(_) => r.x1 = r.x1.min(r.x0 + x as i32),
                    Place::Right { .. } => r.x0 = r.x0.max(r.x1 - x as i32 - 1),
                    Place::Centre(_) => {}
                }
            }
            r
        });
        let clear = if let Place::Box(r) = words.place { r } else { ink };
        scene.borrow_mut().text(clear, ink, words);
        (ink.y1 - ink.y0 + 1) as isize
    }

    /// Draw text inside a box, clearing the box first. Returns the height the text
    /// actually used, not the height of the box.
    pub fn text_in(&self, tl: Point, br: Point, style: GlyphStyle, text: &str) -> isize {
        self.write(Words { place: Place::Box(rect(tl, br)), style, text: text.into() })
    }

    /// Draw one line of text that ends at `right.x`, at most `width` pixels wide.
    pub fn text_right(&self, right: Point, width: u16, style: GlyphStyle, text: &str) {
        self.write(Words { place: Place::Right { x: right.x, y: right.y, width }, style, text: text.into() });
    }

    /// Draw a single line of text at `y`, full width.
    pub fn text(&self, y: isize, style: GlyphStyle, text: &str) -> isize {
        let h = self.line_height(style);
        self.text_in(Point::new(MARGIN, y), Point::new(self.size.x - MARGIN, y + h), style, text);
        h
    }

    /// Draw centred text in a box.
    pub fn text_centered(&self, tl: Point, br: Point, style: GlyphStyle, text: &str) {
        self.write(Words { place: Place::Centre(rect(tl, br)), style, text: text.into() });
    }

    /// Ask `question` in a box in the middle of the screen, over what is there.
    /// `keys` says what to press, for example "Enter: delete · Backspace: keep it".
    /// The app draws its screen, then this, and decides on the next key.
    pub fn ask(&self, question: &str, keys: &str) {
        let (w, h) = (self.size.x, self.size.y);
        let lh = self.line_height(GlyphStyle::Regular);
        let (l, r) = (24, w - 25);
        let (tl, br) = (Point::new(l, h / 2 - 3 * lh), Point::new(r, h / 2 + 3 * lh));
        self.fill(tl, br, PixelColor::Light);
        self.frame(tl, br, 2);
        self.text_in(Point::new(l + 12, tl.y + 12), Point::new(r - 12, br.y - 2 * lh), GlyphStyle::Bold, question);
        self.text_in(Point::new(l + 12, br.y - lh - 10), Point::new(r - 12, br.y - 6), GlyphStyle::Small, keys);
    }

    /// The content area between [`Screen::header`] and [`Screen::footer`] as
    /// inclusive `((x0, y0), (x1, y1))`, known before drawing — pass it as the
    /// `clip` of [`Screen::lines`].
    pub fn content_area(&self) -> ((i32, i32), (i32, i32)) {
        let top = 2 + self.line_height(GlyphStyle::Bold) + 2 + 4;
        let bottom = self.size.y - self.line_height(GlyphStyle::Small) - 2 - 4;
        ((0, top as i32), (self.size.x as i32 - 1, bottom as i32))
    }

    /// Title row with a rule under it. Returns the y where content can start.
    pub fn header(&self, title: &str) -> isize {
        let h = self.line_height(GlyphStyle::Bold);
        self.text_in(Point::new(MARGIN, 2), Point::new(self.size.x - MARGIN, 2 + h), GlyphStyle::Bold, title);
        let y = 2 + h + 2;
        self.line(Point::new(0, y), Point::new(self.size.x - 1, y));
        y + 4
    }

    /// Key-hint row pinned to the bottom with a rule above it. Returns its top y
    /// (the bottom of the content area).
    pub fn footer(&self, hint: &str) -> isize {
        let h = self.line_height(GlyphStyle::Small);
        let top = self.size.y - h - 2;
        self.line(Point::new(0, top - 2), Point::new(self.size.x - 1, top - 2));
        self.text_in(Point::new(MARGIN, top), Point::new(self.size.x - MARGIN, self.size.y - 1), GlyphStyle::Small, hint);
        top - 4
    }

    /// Draw a scrolling list between `top` and `bottom`, the full width of the
    /// screen. The selected row gets a border and a `▸` marker. Returns the number
    /// of visible rows, which callers pass to [`ListState::step`].
    pub fn list<S: AsRef<str>>(&self, top: isize, bottom: isize, items: &[S], state: &ListState) -> usize {
        self.list_in(Point::new(0, top), Point::new(self.size.x - 1, bottom), items, state)
    }

    /// [`list`](Self::list) inside a box, leaving the rest of the screen alone.
    pub fn list_in<S: AsRef<str>>(&self, tl: Point, br: Point, items: &[S], state: &ListState) -> usize {
        let row_h = self.line_height(GlyphStyle::Regular) + 4;
        let visible = rows_that_fit(br.y - tl.y, row_h);
        self.fill(tl, br, PixelColor::Light);
        for (row, idx) in state.visible_range(items.len(), visible).enumerate() {
            let y = tl.y + row as isize * row_h;
            let selected = idx == state.selected;
            let mut label = String::with_capacity(items[idx].as_ref().len() + 4);
            label.push_str(if selected { "▸ " } else { "  " });
            label.push_str(items[idx].as_ref());
            self.text_in(
                Point::new(tl.x + MARGIN + 2, y + 2),
                Point::new(br.x - MARGIN - 1, y + row_h - 2),
                GlyphStyle::Regular,
                &label,
            );
            if selected {
                self.frame(Point::new(tl.x + MARGIN - 2, y), Point::new(br.x - MARGIN + 2, y + row_h - 1), 1);
            }
        }
        let more = |y: isize, sign: &str| {
            self.text_in(Point::new(br.x - 19, y), Point::new(br.x - 1, y + row_h), GlyphStyle::Small, sign);
        };
        if state.top > 0 {
            more(tl.y, "↑");
        }
        if state.top + visible < items.len() {
            more(tl.y + visible as isize * row_h - row_h, "↓");
        }
        visible
    }

    /// Fill many rectangles with one GAM message per batch instead of one
    /// blocking call each (QR modules, game boards, cellular automata).
    /// Each item is `(top_left, bottom_right)`, inclusive.
    pub fn fill_rects(&self, rects: impl IntoIterator<Item = (Point, Point)>, color: PixelColor) {
        if let Some(s) = &self.scene {
            let mut s = s.borrow_mut();
            return rects.into_iter().for_each(|(tl, br)| s.fill(rect(tl, br), color == PixelColor::Dark));
        }
        let style = DrawStyle::new(color, color, 0);
        let mut list = gam::GamObjectList::new(self.gid);
        for (tl, br) in rects {
            let obj = gam::GamObjectType::Rect(Rectangle::new_with_style(tl, br, style));
            if let Err(obj) = list.push(obj) {
                self.gam.draw_list(list).ok();
                list = gam::GamObjectList::new(self.gid);
                list.push(obj).ok();
            }
        }
        self.gam.draw_list(list).ok();
    }

    /// Draw many line segments (dark, `width` px) in batched GAM messages.
    /// Each segment is clipped to `clip` (inclusive corners; usually the
    /// content area) with `fixed::clip_line`, so a figure larger than the
    /// screen is cut at the edge instead of losing whole segments.
    pub fn lines(
        &self,
        segs: impl IntoIterator<Item = ((i32, i32), (i32, i32))>,
        clip: ((i32, i32), (i32, i32)),
        width: isize,
    ) {
        if let Some(s) = &self.scene {
            let mut s = s.borrow_mut();
            for (a, b) in segs {
                if let Some((a, b)) = precursor_appkit_core::fixed::clip_line(a, b, clip.0, clip.1) {
                    s.line(a, b);
                }
            }
            return;
        }
        let style = DrawStyle::new(PixelColor::Dark, PixelColor::Dark, width);
        let mut list = gam::GamObjectList::new(self.gid);
        for (a, b) in segs {
            let Some((a, b)) = precursor_appkit_core::fixed::clip_line(a, b, clip.0, clip.1) else { continue };
            let line = Line::new_with_style(
                Point::new(a.0 as isize, a.1 as isize),
                Point::new(b.0 as isize, b.1 as isize),
                style,
            );
            if let Err(obj) = list.push(gam::GamObjectType::Line(line)) {
                self.gam.draw_list(list).ok();
                list = gam::GamObjectList::new(self.gid);
                list.push(obj).ok();
            }
        }
        self.gam.draw_list(list).ok();
    }

    /// Draw many circles (`width` px outline; `fill` fills them dark) in
    /// batched GAM messages. Items are `(center, radius)`. Unfilled circles
    /// have no fill at all (`fill_color: None`), so overlapping outlines don't
    /// erase each other (a Light fill wiped Seed of Life). Circles are not
    /// clipped: repaint the header/footer afterwards if they can overlap.
    pub fn circles(&self, items: impl IntoIterator<Item = ((i32, i32), i32)>, width: isize, fill: bool) {
        if let Some(s) = &self.scene {
            let mut s = s.borrow_mut();
            return items.into_iter().for_each(|(c, r)| s.circle(c, r, width as i32, fill));
        }
        let mut style = DrawStyle::new(PixelColor::Dark, PixelColor::Dark, width);
        if !fill {
            style.fill_color = None;
        }
        let mut list = gam::GamObjectList::new(self.gid);
        for (c, r) in items {
            let circ = Circle::new_with_style(Point::new(c.0 as isize, c.1 as isize), r as isize, style);
            if let Err(obj) = list.push(gam::GamObjectType::Circ(circ)) {
                self.gam.draw_list(list).ok();
                list = gam::GamObjectList::new(self.gid);
                list.push(obj).ok();
            }
        }
        self.gam.draw_list(list).ok();
    }

    /// Wrapped text between `y` and `bottom` with the standard margins.
    /// Returns the next free y (with a small gap), or `y` if there's no room.
    pub fn para(&self, y: isize, bottom: isize, style: GlyphStyle, text: &str) -> isize {
        if y >= bottom {
            return y;
        }
        y + self.text_in(Point::new(MARGIN, y), Point::new(self.size.x - MARGIN, bottom), style, text) + 4
    }

    /// Show what has been drawn. Call once per frame. On a
    /// [`buffered`](Self::buffered) screen this does the drawing, and nothing at
    /// all if nothing changed.
    pub fn flush(&self) {
        if let Some(s) = &self.scene {
            let mut pen = Pen::new(&self.gam, self.gid);
            let did = s.borrow_mut().flush(&mut pen);
            pen.send();
            if !did {
                return;
            }
        }
        // GAM drops a redraw that comes within RATE_LIMIT_MS of the last one, and
        // the screen would keep the older picture until something else redraws.
        // This waits out our own last one; `follow_up` takes care of the others.
        let since = self.tt.elapsed_ms().saturating_sub(self.flushed_ms.get());
        if since <= gam::RATE_LIMIT_MS as u64 {
            self.tt.sleep_ms((gam::RATE_LIMIT_MS as u64 + 1 - since) as usize).ok();
        }
        self.gam.redraw().ok();
        self.flushed_ms.set(self.tt.elapsed_ms());
        self.settle.flushed();
    }
}
