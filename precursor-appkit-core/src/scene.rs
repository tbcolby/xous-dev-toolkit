//! What is on the screen, so that a new frame costs only what changed.
//!
//! Xous paints rectangles one pixel at a time: wiping a Precursor's canvas takes
//! about 180 ms of its 100 MHz CPU, and a wrapped text box is wiped before it is
//! written. An app that clears and redraws everything on each key press spends
//! half a second doing it. [`Scene`] lets apps keep that simple style: they
//! describe the whole frame, and [`Scene::flush`] works out the few rectangles,
//! lines and texts that turn the last frame into this one.
//!
//! Shapes are painted into a one-bit copy kept here. Text can't be (the fonts
//! belong to the graphics server), so a text is remembered as what it says and
//! the box its letters may touch. After a flush every pixel is what drawing the
//! whole frame from nothing would have left; the tests check that against a
//! simulated screen on thousands of random frames.
//!
//! Pure: `precursor_appkit::screen::Screen` feeds it and carries out the result.

use alloc::vec::Vec;

/// A rectangle by its corners, both inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Rect {
    pub const fn new(x0: i32, y0: i32, x1: i32, y1: i32) -> Self { Self { x0, y0, x1, y1 } }

    pub fn is_empty(&self) -> bool { self.x1 < self.x0 || self.y1 < self.y0 }

    pub fn meets(&self, o: &Rect) -> bool {
        !self.is_empty() && !o.is_empty() && self.x0 <= o.x1 && o.x0 <= self.x1 && self.y0 <= o.y1 && o.y0 <= self.y1
    }

    pub fn clip(&self, o: &Rect) -> Rect {
        Rect::new(self.x0.max(o.x0), self.y0.max(o.y0), self.x1.min(o.x1), self.y1.min(o.y1))
    }
}

/// Carries out the drawing a flush decides on, in the order it is called.
pub trait Paint<T> {
    fn rect(&mut self, r: Rect, dark: bool);
    /// One-pixel dark line, both ends included, by the graphics server's own steps.
    fn line(&mut self, a: (i32, i32), b: (i32, i32));
    /// Write a text. With `clear` its box must be wiped first; without, the space
    /// it covers is already light and wiping it would only waste time.
    fn text(&mut self, what: &T, clear: bool);
}

/// One bit a pixel, 1 = set.
#[derive(Clone)]
struct Plane {
    w: i32,
    h: i32,
    stride: usize,
    bits: Vec<u32>,
}

impl Plane {
    fn new(w: i32, h: i32, set: bool) -> Self {
        let stride = (w.max(0) as usize).div_ceil(32);
        let mut p = Self { w, h, stride, bits: alloc::vec![0; stride * h.max(0) as usize] };
        if set {
            p.set_all(true);
        }
        p
    }

    /// Bits past the right edge stay 0, so that whole words can be compared.
    fn set_all(&mut self, on: bool) {
        self.bits.fill(if on { !0 } else { 0 });
        if on && self.w % 32 != 0 {
            let last = (1u32 << (self.w % 32)) - 1;
            for y in 1..=self.h as usize {
                self.bits[y * self.stride - 1] = last;
            }
        }
    }

    fn span(&mut self, y: i32, x0: i32, x1: i32, on: bool) {
        let (x0, x1) = (x0.max(0), x1.min(self.w - 1));
        if y < 0 || y >= self.h || x0 > x1 {
            return;
        }
        let row = y as usize * self.stride;
        let (a, b) = (x0 as usize / 32, x1 as usize / 32);
        for i in a..=b {
            let mut m = !0u32;
            if i == a {
                m &= !0 << (x0 % 32);
            }
            if i == b {
                m &= !0 >> (31 - x1 % 32);
            }
            if on {
                self.bits[row + i] |= m
            } else {
                self.bits[row + i] &= !m
            }
        }
    }

    fn fill(&mut self, r: Rect, on: bool) {
        for y in r.y0.max(0)..=r.y1.min(self.h - 1) {
            self.span(y, r.x0, r.x1, on);
        }
    }

    fn dot(&mut self, x: i32, y: i32, on: bool) {
        if x >= 0 && y >= 0 && x < self.w && y < self.h {
            let (i, m) = (y as usize * self.stride + x as usize / 32, 1u32 << (x % 32));
            if on {
                self.bits[i] |= m
            } else {
                self.bits[i] &= !m
            }
        }
    }

    fn get(&self, x: i32, y: i32) -> bool {
        x >= 0
            && y >= 0
            && x < self.w
            && y < self.h
            && self.bits[y as usize * self.stride + x as usize / 32] >> (x % 32) & 1 == 1
    }

    fn row(&self, y: i32) -> &[u32] { &self.bits[y as usize * self.stride..][..self.stride] }
}

#[derive(Clone)]
struct Text<T> {
    /// Wiped before the letters are written.
    clear: Rect,
    /// Where letters may be, inside `clear`.
    used: Rect,
    what: T,
}

#[derive(Clone)]
struct Frame<T> {
    dark: Plane,
    /// 1 where `dark` is what the screen shows; 0 where a text decides.
    known: Plane,
    texts: Vec<Text<T>>,
}

/// The frame being drawn and the one on the screen.
pub struct Scene<T> {
    area: Rect,
    now: Frame<T>,
    /// `None`: no idea what the screen shows (first frame, or another app drew on it).
    shown: Option<Frame<T>>,
    /// Slanted lines in this frame, which are cheaper to send as lines than as dots.
    lines: Vec<((i32, i32), (i32, i32))>,
    touched: bool,
}

/// Two runs closer than this are sent as one: a pixel costs about 1 µs, a rectangle about 25.
const JOIN: i32 = 20;
const MAX_LINES: usize = 2048;

/// The steps the graphics server takes along a line.
fn walk(a: (i32, i32), b: (i32, i32), mut f: impl FnMut(i32, i32)) {
    let (mut x, mut y) = a;
    let (dx, dy) = ((b.0 - a.0).abs(), -(b.1 - a.1).abs());
    let (sx, sy) = (if a.0 < b.0 { 1 } else { -1 }, if a.1 < b.1 { 1 } else { -1 });
    let mut err = dx + dy;
    loop {
        f(x, y);
        if (x, y) == b {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x += sx;
        }
        if e2 <= dx {
            err += dx;
            y += sy;
        }
    }
}

/// First bit at or after `x` whose value (flipped by `flip`) is 1, or `w`.
fn seek(w: i32, x: i32, word: impl Fn(usize) -> u32) -> i32 {
    if x >= w {
        return w;
    }
    let mut i = x as usize / 32;
    let mut v = word(i) & (!0 << (x % 32));
    while v == 0 {
        i += 1;
        if i as i32 * 32 >= w {
            return w;
        }
        v = word(i);
    }
    (i as i32 * 32 + v.trailing_zeros() as i32).min(w)
}

/// Send, as few rectangles as is worth the trouble, every pixel in `need` that is
/// wanted `dark`. `look` gives a word of the pixels that may be painted over
/// freely, and of what they should be, so near neighbours are joined and equal
/// rows stacked.
fn runs(need: &Plane, look: impl Fn(usize) -> (u32, u32), dark: bool, mut out: impl FnMut(Rect)) {
    let flip = if dark { 0 } else { !0 };
    let mut open: Vec<Rect> = Vec::new();
    let mut next: Vec<Rect> = Vec::new();
    for y in 0..need.h {
        let (n, at) = (need.row(y), y as usize * need.stride);
        if n.iter().any(|&w| w != 0) {
            let want = |i: usize| n[i] & (look(at + i).1 ^ flip);
            let free = |i: usize| look(at + i).0 & (look(at + i).1 ^ flip);
            let mut x = seek(need.w, 0, want);
            let mut o = 0;
            while x < need.w {
                let limit = seek(need.w, x, |i| !free(i));
                let mut end = seek(need.w, x, |i| !want(i));
                let mut more = seek(need.w, end, want);
                while more < limit && more - end <= JOIN {
                    end = seek(need.w, more, |i| !want(i));
                    more = seek(need.w, end, want);
                }
                // `open` is in order of x0, and so are the runs of this row.
                while o < open.len() && open[o].x0 < x {
                    o += 1;
                }
                if o < open.len() && open[o].x0 == x && open[o].x1 == end - 1 {
                    next.push(Rect { y1: y, ..open[o] });
                    open[o].y1 = -1; // taken over
                } else {
                    next.push(Rect::new(x, y, end - 1, y));
                }
                x = more;
            }
        }
        for r in open.drain(..) {
            if r.y1 >= 0 {
                out(r);
            }
        }
        core::mem::swap(&mut open, &mut next);
    }
    open.drain(..).for_each(out);
}

impl<T: PartialEq + Clone> Scene<T> {
    pub fn new(w: i32, h: i32) -> Self {
        Self {
            area: Rect::new(0, 0, w - 1, h - 1),
            now: Frame { dark: Plane::new(w, h, false), known: Plane::new(w, h, true), texts: Vec::new() },
            shown: None,
            lines: Vec::new(),
            touched: true,
        }
    }

    pub fn size(&self) -> (i32, i32) { (self.area.x1 + 1, self.area.y1 + 1) }

    /// The screen may show anything now (another app, a menu or a dialog was
    /// there): the next flush paints all of it.
    pub fn invalidate(&mut self) {
        self.shown = None;
        self.touched = true;
    }

    /// Start again from an empty, light screen.
    pub fn clear(&mut self) {
        self.now.dark.set_all(false);
        self.now.known.set_all(true);
        self.now.texts.clear();
        self.lines.clear();
        self.touched = true;
    }

    pub fn fill(&mut self, r: Rect, dark: bool) {
        self.now.dark.fill(r, dark);
        self.now.known.fill(r, true);
        self.touched = true;
        // A text with nothing left to show needn't be written, or remembered.
        let full = r.clip(&self.area);
        self.now.texts.retain(|t| t.used.clip(&full) != t.used);
    }

    /// An outline `width` pixels thick, inside `r`. Leaves what is within alone.
    pub fn frame(&mut self, r: Rect, width: i32, dark: bool) {
        if r.is_empty() || width <= 0 {
            return;
        }
        if 2 * width > r.x1 - r.x0 || 2 * width > r.y1 - r.y0 {
            return self.fill(r, dark);
        }
        let n = width - 1;
        self.fill(Rect { y1: r.y0 + n, ..r }, dark);
        self.fill(Rect { y0: r.y1 - n, ..r }, dark);
        self.fill(Rect { x1: r.x0 + n, ..r }, dark);
        self.fill(Rect { x0: r.x1 - n, ..r }, dark);
    }

    fn dot(&mut self, x: i32, y: i32, dark: bool) {
        self.now.dark.dot(x, y, dark);
        self.now.known.dot(x, y, true);
    }

    /// A dark line, one pixel wide. The part outside the screen is left out.
    pub fn line(&mut self, a: (i32, i32), b: (i32, i32)) {
        if a.0 == b.0 || a.1 == b.1 {
            let r = Rect::new(a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1));
            return self.fill(r, true);
        }
        self.touched = true;
        walk(a, b, |x, y| self.dot(x, y, true));
        if self.lines.len() < MAX_LINES {
            self.lines.push((a, b));
        }
    }

    /// A circle as the graphics server draws one: an outline `width` thick, and
    /// the inside if `fill`.
    pub fn circle(&mut self, c: (i32, i32), r: i32, width: i32, fill: bool) {
        if r < 0 {
            return;
        }
        self.touched = true;
        let inner = r - width + 1;
        let (lo, hi) = (inner * inner - inner, r * r + inner);
        for dy in -r..=r {
            // Inside `len < hi` (or the fill's `len <= r*r + 1`) and beyond `len > lo`.
            let reach = |lim: i32| (0..=r).rev().find(|x| x * x + dy * dy <= lim);
            let Some(out) = reach(if fill { (hi - 1).max(r * r + 1) } else { hi - 1 }) else { continue };
            let y = c.1 + dy;
            match (!fill).then(|| reach(lo)).flatten() {
                Some(hole) => {
                    for (x0, x1) in [(c.0 - out, c.0 - hole - 1), (c.0 + hole + 1, c.0 + out)] {
                        self.now.dark.span(y, x0, x1, true);
                        self.now.known.span(y, x0, x1, true);
                    }
                }
                None => {
                    self.now.dark.span(y, c.0 - out, c.0 + out, true);
                    self.now.known.span(y, c.0 - out, c.0 + out, true);
                }
            }
        }
    }

    /// A text that wipes `clear` and then writes letters within `used`.
    pub fn text(&mut self, clear: Rect, used: Rect, what: T) {
        self.fill(clear, false);
        let used = used.clip(&clear).clip(&self.area);
        if used.is_empty() {
            return;
        }
        self.now.known.fill(used, false);
        self.now.texts.push(Text { clear, used, what });
    }

    /// Where the letters of an identical text are, if one is on the screen or in
    /// this frame, which saves asking the graphics server to measure it.
    pub fn find_text(&self, what: &T) -> Option<Rect> {
        let on = self.shown.iter().flat_map(|f| f.texts.iter());
        on.chain(self.now.texts.iter()).find(|t| t.what == *what).map(|t| t.used)
    }

    /// Bring the screen up to date. Returns false if there was nothing to do.
    pub fn flush(&mut self, to: &mut impl Paint<T>) -> bool {
        if !self.touched {
            return false;
        }
        self.touched = false;
        let (w, h) = self.size();
        let mut old = self.shown.take().unwrap_or_else(|| Frame {
            dark: Plane::new(w, h, false),
            known: Plane::new(w, h, false),
            texts: Vec::new(),
        });
        let new = &self.now;
        let stays = keep(&old, new);

        // First pass: everything but the letters. Space for a text about to be
        // written has to be light.
        let mut letters = Plane::new(w, h, false);
        for (t, _) in new.texts.iter().zip(&stays).filter(|(_, s)| !**s) {
            letters.fill(t.used, true);
        }
        // No copies of the screen beyond `letters` and `need`: an app's memory is
        // 512 KB, and one screen is 21 KB.
        let mut need = Plane::new(w, h, false);
        let mut work = false;
        for i in 0..need.bits.len() {
            let l = letters.bits[i];
            let (may, value) = (new.known.bits[i] | l, new.dark.bits[i] & !l);
            need.bits[i] = may & (!old.known.bits[i] | (old.dark.bits[i] ^ value));
            work |= need.bits[i] != 0;
        }
        let mut did = work;
        if work {
            let look = |i: usize| (new.known.bits[i] | letters.bits[i], new.dark.bits[i] & !letters.bits[i]);
            runs(&need, look, false, |r| to.rect(r, false));
            for &(a, b) in &self.lines {
                let (mut on, mut fresh, mut all) = (0, 0, true);
                walk(a, b, |x, y| {
                    on += 1;
                    fresh += need.get(x, y) as i32;
                    all &= new.dark.get(x, y) && new.known.get(x, y) && !letters.get(x, y);
                });
                // As dots a line takes a rectangle for every step across.
                let steps = (a.0 - b.0).abs().min((a.1 - b.1).abs());
                if all && steps > 1 && fresh * 2 > on {
                    to.line(a, b);
                    walk(a, b, |x, y| need.dot(x, y, false));
                }
            }
            runs(&need, look, true, |r| to.rect(r, true));
        }

        // Then the texts that changed, and whatever is drawn on top of them.
        let mut over = false;
        letters.set_all(false);
        for (j, (t, _)) in new.texts.iter().zip(&stays).enumerate().filter(|(_, (_, s))| !**s) {
            let messy = new.texts[..j].iter().zip(&stays).any(|(u, s)| !*s && u.used.meets(&t.clear));
            to.text(&t.what, messy);
            letters.fill(if messy { t.clear } else { t.used }, true);
            over = true;
            did = true;
        }
        if over {
            let mut any = false;
            for i in 0..need.bits.len() {
                need.bits[i] = letters.bits[i] & new.known.bits[i];
                any |= need.bits[i] != 0;
            }
            if any {
                let look = |i: usize| (new.known.bits[i], new.dark.bits[i]);
                runs(&need, look, false, |r| to.rect(r, false));
                runs(&need, look, true, |r| to.rect(r, true));
            }
        }
        old.dark.bits.copy_from_slice(&new.dark.bits);
        old.known.bits.copy_from_slice(&new.known.bits);
        old.texts.clone_from(&new.texts);
        self.shown = Some(old);
        self.lines.clear();
        did
    }
}

/// Which texts of the new frame are on the screen already, whole and untouched.
fn keep<T: PartialEq>(old: &Frame<T>, new: &Frame<T>) -> Vec<bool> {
    let mut from: Vec<Option<usize>> = alloc::vec![None; new.texts.len()];
    let mut gone = alloc::vec![true; old.texts.len()];
    let mut next = 0;
    for (n, t) in new.texts.iter().enumerate() {
        // In the same order only: which of two overlapping texts is on top matters.
        let found = (next..old.texts.len()).find(|&o| {
            let u = &old.texts[o];
            u.used == t.used && u.clear == t.clear && u.what == t.what
        });
        if let Some(o) = found {
            (from[n], gone[o], next) = (Some(o), false, o + 1);
        }
    }
    loop {
        let mut again = false;
        for n in 0..new.texts.len() {
            let Some(o) = from[n] else { continue };
            let r = new.texts[n].used;
            let spoilt = (old.texts.iter().zip(&gone)).any(|(u, g)| *g && u.clear.meets(&r))
                || new.texts.iter().zip(&from).any(|(u, f)| f.is_none() && u.clear.meets(&r))
                || uncovered(old, new, r);
            if spoilt {
                from[n] = None;
                gone[o] = true;
                again = true;
            }
        }
        if !again {
            return from.iter().map(|f| f.is_some()).collect();
        }
    }
}

/// Was a shape on top of the text in `r` that isn't there any more?
fn uncovered<T>(old: &Frame<T>, new: &Frame<T>, r: Rect) -> bool {
    let mut mask = Plane::new(old.known.w, 1, false);
    mask.span(0, r.x0, r.x1, true);
    (r.y0..=r.y1).any(|y| {
        let (o, n) = (old.known.row(y), new.known.row(y));
        (0..mask.stride).any(|i| o[i] & !n[i] & mask.bits[i] != 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;

    /// A text for the tests: its box, its letters' box and a number for its look.
    type What = (Rect, Rect, u32);

    /// A screen as slow and simple as the real one.
    #[derive(Clone)]
    struct Glass {
        w: i32,
        px: Vec<bool>,
        rects: usize,
        area: i64,
        texts: usize,
        lines: usize,
    }

    impl Glass {
        fn new(w: i32, h: i32, junk: u32) -> Self {
            let px = (0..w * h).map(|i| (i as u32).wrapping_mul(junk) >> 7 & 1 == 1).collect();
            Self { w, px, rects: 0, area: 0, texts: 0, lines: 0 }
        }

        fn put(&mut self, x: i32, y: i32, on: bool) {
            if x >= 0 && y >= 0 && x < self.w && ((y * self.w + x) as usize) < self.px.len() {
                self.px[(y * self.w + x) as usize] = on;
            }
        }

        fn ink(what: &What, x: i32, y: i32) -> bool {
            ((x * 7 + y * 13) as u32 ^ what.2).wrapping_mul(2654435761) >> 29 < 3
        }
    }

    impl Paint<What> for Glass {
        fn rect(&mut self, r: Rect, dark: bool) {
            self.rects += 1;
            self.area += (r.x1 - r.x0 + 1) as i64 * (r.y1 - r.y0 + 1) as i64;
            for y in r.y0..=r.y1 {
                for x in r.x0..=r.x1 {
                    self.put(x, y, dark)
                }
            }
        }

        fn line(&mut self, a: (i32, i32), b: (i32, i32)) {
            self.lines += 1;
            walk(a, b, |x, y| self.put(x, y, true));
        }

        fn text(&mut self, what: &What, clear: bool) {
            self.texts += 1;
            if clear {
                self.rect(what.0, false);
            }
            let r = what.1.clip(&what.0);
            for y in r.y0..=r.y1 {
                for x in r.x0..=r.x1 {
                    if Self::ink(what, x, y) {
                        self.put(x, y, true) // letters only ever add ink
                    }
                }
            }
        }
    }

    struct Dice(u64);

    impl Dice {
        fn upto(&mut self, n: i32) -> i32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 33) % n.max(1) as u64) as i32
        }

        fn rect(&mut self, w: i32, h: i32) -> Rect {
            let (x, y) = (self.upto(w + 10) - 5, self.upto(h + 10) - 5);
            let (a, b) = if self.upto(4) == 0 { (w, h) } else { (w / 3, 12) };
            Rect::new(x, y, x + self.upto(a), y + self.upto(b))
        }
    }

    #[derive(Clone, Debug)]
    enum Op {
        Fill(Rect, bool),
        Frame(Rect, i32),
        Line((i32, i32), (i32, i32)),
        Circle((i32, i32), i32, i32, bool),
        Text(What),
    }

    fn random_op(d: &mut Dice, w: i32, h: i32) -> Op {
        match d.upto(8) {
            0 | 1 => Op::Fill(d.rect(w, h), d.upto(2) == 0),
            2 => Op::Frame(d.rect(w, h), 1 + d.upto(2)),
            3 => Op::Line((d.upto(w), d.upto(h)), (d.upto(w), d.upto(h))),
            4 => Op::Circle((d.upto(w), d.upto(h)), d.upto(20), 1 + d.upto(2), d.upto(2) == 0),
            _ => {
                let c = d.rect(w, h);
                let u = Rect::new(c.x0, c.y0, c.x1 - d.upto(9), c.y1 - d.upto(4));
                Op::Text((c, u, d.upto(4) as u32))
            }
        }
    }

    /// Do it the slow way, straight to the glass.
    fn direct(g: &mut Glass, op: &Op) {
        match op {
            Op::Fill(r, dark) => g.rect(*r, *dark),
            Op::Frame(r, n) => {
                for y in r.y0..=r.y1 {
                    for x in r.x0..=r.x1 {
                        if y < r.y0 + n || y > r.y1 - n || x < r.x0 + n || x > r.x1 - n {
                            g.put(x, y, true)
                        }
                    }
                }
            }
            Op::Line(a, b) => g.line(*a, *b),
            Op::Circle(c, r, width, fill) => {
                // The graphics server's own tests for border and inside.
                let i = r - width + 1;
                for y in -r..=*r {
                    for x in -r..=*r {
                        let len = x * x + y * y;
                        if (len > i * i - i && len < r * r + i) || (*fill && len <= r * r + 1) {
                            g.put(c.0 + x, c.1 + y, true)
                        }
                    }
                }
            }
            Op::Text(t) => g.text(t, true),
        }
    }

    fn add(s: &mut Scene<What>, op: &Op) {
        match op {
            Op::Fill(r, dark) => s.fill(*r, *dark),
            Op::Frame(r, n) => s.frame(*r, *n, true),
            Op::Line(a, b) => s.line(*a, *b),
            Op::Circle(c, r, width, fill) => s.circle(*c, *r, *width, *fill),
            Op::Text(t) => s.text(t.0, t.1, *t),
        }
    }

    fn differ(a: &Glass, b: &Glass) -> Option<(i32, i32)> {
        (0..a.px.len()).find(|&i| a.px[i] != b.px[i]).map(|i| (i as i32 % a.w, i as i32 / a.w))
    }

    #[test]
    fn every_flush_leaves_what_drawing_it_all_would() {
        for seed in 0..600u64 {
            let mut d = Dice(seed * 7919 + 1);
            let (w, h) = [(64, 40), (97, 60), (33, 80)][seed as usize % 3];
            let mut glass = Glass::new(w, h, 2654435761);
            let mut s: Scene<What> = Scene::new(w, h);
            let mut ops: Vec<Op> = Vec::new();
            for frame in 0..14 {
                match d.upto(10) {
                    // A new picture, or the old one with a change or two, or more on top.
                    0 => ops = (0..d.upto(12)).map(|_| random_op(&mut d, w, h)).collect(),
                    1 => {
                        // something else drew over the screen
                        glass.px = Glass::new(w, h, 40503 + frame).px;
                        s.invalidate();
                    }
                    2 | 3 => {
                        for _ in 0..1 + d.upto(3) {
                            let op = random_op(&mut d, w, h);
                            add(&mut s, &op);
                            ops.push(op);
                        }
                        s.flush(&mut glass);
                        let mut plain = Glass::new(w, h, 0);
                        ops.iter().for_each(|o| direct(&mut plain, o));
                        assert_eq!(differ(&glass, &plain), None, "seed {seed} frame {frame} (added to) {ops:?}");
                        continue;
                    }
                    _ => {
                        for _ in 0..1 + d.upto(2) {
                            let i = d.upto(ops.len() as i32 + 1) as usize;
                            match d.upto(3) {
                                0 if i < ops.len() => drop(ops.remove(i)),
                                1 if i < ops.len() => ops[i] = random_op(&mut d, w, h),
                                _ => ops.insert(i, random_op(&mut d, w, h)),
                            }
                        }
                    }
                }
                s.clear();
                ops.iter().for_each(|o| add(&mut s, o));
                s.flush(&mut glass);
                let mut plain = Glass::new(w, h, 0);
                ops.iter().for_each(|o| direct(&mut plain, o));
                assert_eq!(differ(&glass, &plain), None, "seed {seed} frame {frame} {ops:?}");
            }
        }
    }

    fn row(i: i32, on: bool) -> Op {
        let c = Rect::new(8, 30 + i * 23, 327, 48 + i * 23);
        Op::Text((c, Rect { x1: 150, ..c }, if on { 100 } else { i as u32 }))
    }

    fn menu(s: &mut Scene<What>, sel: i32) {
        s.clear();
        for i in 0..14 {
            add(s, &row(i, i == sel));
        }
        s.frame(Rect::new(4, 28 + sel * 23, 331, 50 + sel * 23), 1, true);
    }

    #[test]
    fn the_same_frame_again_costs_nothing() {
        let mut g = Glass::new(336, 503, 77);
        let mut s = Scene::new(336, 503);
        menu(&mut s, 3);
        assert!(s.flush(&mut g));
        (g.rects, g.texts) = (0, 0);
        menu(&mut s, 3);
        assert!(!s.flush(&mut g));
        assert!(!s.flush(&mut g));
        assert_eq!((g.rects, g.texts), (0, 0));
    }

    #[test]
    fn moving_down_a_menu_touches_two_rows() {
        let mut g = Glass::new(336, 503, 77);
        let mut s = Scene::new(336, 503);
        menu(&mut s, 3);
        s.flush(&mut g);
        (g.rects, g.texts, g.area) = (0, 0, 0);
        menu(&mut s, 4);
        s.flush(&mut g);
        assert_eq!(g.texts, 2);
        assert!(g.area < 336 * 503 / 15, "{} pixels", g.area);
        assert!(g.rects < 12, "{} rectangles", g.rects);
    }

    #[test]
    fn a_curve_goes_out_as_lines_and_only_once() {
        let mut g = Glass::new(300, 300, 0);
        let mut s: Scene<What> = Scene::new(300, 300);
        let seg = |i: i32| ((10 + i * 7, 20 + i * 5), (17 + i * 7, 25 + i * 5));
        s.clear();
        (0..20).for_each(|i| s.line(seg(i).0, seg(i).1));
        s.flush(&mut g);
        assert_eq!(g.lines, 20);
        g.lines = 0;
        s.clear();
        (0..22).for_each(|i| s.line(seg(i).0, seg(i).1));
        s.flush(&mut g);
        assert_eq!(g.lines, 2);
    }

    #[test]
    fn a_text_is_found_again_without_measuring() {
        let mut s: Scene<String> = Scene::new(100, 50);
        let (c, u) = (Rect::new(0, 0, 90, 30), Rect::new(0, 0, 40, 14));
        s.text(c, u, "hello".into());
        assert_eq!(s.find_text(&"hello".into()), Some(u));
        assert_eq!(s.find_text(&"hullo".into()), None);
    }
}
