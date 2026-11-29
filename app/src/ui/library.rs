//! The library and the player bar, through Spotify's Web API
//! ([`crate::spotify`]) with the user's own app.
//!
//! The player bar takes the place of the playback buttons in every style
//! once Spotify is connected. The library is a panel over whatever style
//! plays (Ctrl+B or the bar's button), in three columns: on the left the
//! songs of what's picked (an album, a playlist), in the middle the pages
//! (home, playlists, artists, albums, the artist's albums on a carousel)
//! or what the search found, on the right what comes next. The search
//! field stays on top.
//!
//! Every list and grid scrolls up and down with the wheel, a notch a step;
//! the carousel turns a card a notch. The wheel over the bar sets the
//! volume, a percent a notch.
//!
//! A while without the mouse or keys and all of it goes, the bar too,
//! leaving the style alone; the next move brings it back as it was.

#[path = "library/pages.rs"]
mod pages;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, CursorIcon, FontFamily, FontId, Mesh, Painter, Pos2, Rect, Shape,
    Stroke, TextureHandle, TextureId, Vec2,
};
use mv_core::{NowPlaying, PlaybackState, Repeat};

use super::screen::Action;
use super::{BOLD, REGULAR};
use crate::glass;
use crate::spotify::{Album, Card, Cmd, Found, Home, Kind, Player, Queue, Spotify, Status};

/// How often Spotify is asked what plays.
const POLL: Duration = Duration::from_millis(3000);
/// How often what comes next is asked for while the library is open.
const QUEUE_POLL: Duration = Duration::from_secs(10);
/// How old the home page may get before it's asked for again on opening.
const HOME_STALE: Duration = Duration::from_secs(300);
/// Typing settles this long before the search goes out.
const SEARCH_DELAY: Duration = Duration::from_millis(300);
/// How long a failed request shows above the bar.
const ERROR_SHOWN: Duration = Duration::from_secs(4);
/// Without the mouse or keys this long, everything hides, the library
/// too, leaving the style alone.
const IDLE: Duration = Duration::from_secs(5);
/// How long hiding and coming back take, in seconds.
const FADE: f32 = 0.35;
/// Sleep timer steps, in minutes; a click goes to the next one.
const SLEEP_STEPS: [u64; 4] = [15, 30, 60, 0];
const GREEN: Color32 = Color32::from_rgb(30, 215, 96);
const MOON: char = '\u{e58e}';
const BOOKS: char = '\u{ecac}';
const HEART: char = '\u{e2a8}';
/// The liked songs' cover, the way Spotify paints it.
const LIKED: Color32 = Color32::from_rgb(86, 62, 214);
const SEARCH_ID: &str = "ozbeat-library-search";
/// A wheel notch scrolls a list or a grid this far (times the scale).
const NOTCH: f32 = 96.0;

/// The library's pages, in the tabs over the middle.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(super) enum Page {
    #[default]
    Home,
    Playlists,
    Artists,
    Albums,
    /// The albums of whoever plays, or of the artist picked.
    Artist,
}

/// What the search shows.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Filter {
    #[default]
    All,
    Tracks,
    Artists,
    Albums,
    Playlists,
    Podcasts,
}

/// The user's choices for the library, from the settings.
#[derive(Clone, Debug)]
pub struct Prefs {
    /// Everything bigger or smaller (1 = normal).
    pub scale: f32,
    /// About how wide a grid's card is, in the library's units.
    pub card: f32,
    /// Songs in lower rows, more of them in sight.
    pub compact: bool,
    /// The artist's albums on the turning carousel (else a grid).
    pub carousel: bool,
    /// The volume at the slider's far end, in percent.
    pub volume_max: u8,
    /// The playlists in the user's order, by uri; the rest after.
    pub order: Vec<String>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self { scale: 1.0, card: 190.0, compact: false, carousel: true, volume_max: 100, order: Vec::new() }
    }
}

/// What the library and the bar draw from.
pub(super) struct View<'a> {
    pub rect: Rect,
    pub np: &'a NowPlaying,
    pub cover: Option<TextureId>,
    pub song_position: Option<Duration>,
    pub accent: Color32,
    pub prefs: &'a Prefs,
}

/// What Spotify said last, taken when it changes rather than every frame.
#[derive(Default)]
struct Snap {
    albums: Vec<Card>,
    albums_of: (String, String),
    pinned: bool,
    album: Option<Album>,
    results: Option<Found>,
    player: Option<Player>,
    devices: Vec<crate::spotify::Device>,
    playlists: Option<Vec<Card>>,
    needs_login: bool,
    home: Home,
    queue: Option<Queue>,
    radio: Option<String>,
}

/// A list's place: where it is and where the wheel sends it.
#[derive(Default, Clone, Copy)]
struct Scroll {
    at: f32,
    to: f32,
}

impl Scroll {
    /// Moves by `by` (down is more), within `0..=max`, gliding.
    fn update(&mut self, by: f32, max: f32, dt: f32) {
        let max = max.max(0.0);
        self.to = (self.to + by).clamp(0.0, max);
        self.at = self.at.clamp(0.0, max);
        self.at += (self.to - self.at) * (1.0 - (-dt * 18.0).exp());
        if (self.to - self.at).abs() < 0.5 {
            self.at = self.to;
        }
    }

    fn jump(&mut self, to: f32) {
        self.at = to.max(0.0);
        self.to = self.at;
    }

    fn moving(&self) -> bool {
        self.at != self.to
    }
}

/// The wheel this frame, read from its own events: a notch is a notch,
/// not smoothed into the next frames (where it would land on whatever
/// the mouse has moved to by then).
#[derive(Default, Clone, Copy)]
struct Wheel {
    /// Notches (a mouse), down positive.
    lines: f32,
    /// Points (a touchpad or a finger), down positive.
    points: f32,
    shift: bool,
}

impl Wheel {
    fn read(i: &egui::InputState) -> Self {
        let mut w = Self { shift: i.modifiers.shift, ..Self::default() };
        for e in &i.events {
            if let egui::Event::MouseWheel { unit, delta, .. } = e {
                // Egui's delta moves the content: down the page is negative.
                let d = if delta.y != 0.0 { -delta.y } else { -delta.x };
                match unit {
                    egui::MouseWheelUnit::Line => w.lines += d,
                    egui::MouseWheelUnit::Point => w.points += d,
                    egui::MouseWheelUnit::Page => w.lines += d * 8.0,
                }
            }
        }
        // A finger dragging on a touch screen scrolls too.
        if i.any_touches() && i.pointer.primary_down() {
            w.points -= i.pointer.delta().y;
        }
        w
    }

    /// How far a list moves, with `notch` points a notch.
    fn px(self, notch: f32) -> f32 {
        self.lines * notch + self.points
    }

    fn any(self) -> bool {
        self.lines != 0.0 || self.points != 0.0
    }
}

#[derive(Default)]
pub(super) struct Library {
    /// The library panel is open (it may still be hidden while nothing moves).
    pub open: bool,
    page: Page,
    filter: Filter,
    snap: Arc<Snap>,
    snap_version: u64,
    /// The playlists were asked for since the library last opened.
    playlists_asked: bool,
    home_asked: Option<Instant>,
    queue_asked: Option<Instant>,
    covers: HashMap<String, TextureHandle>,
    /// Where the carousel is (animated) and where it's going, as card indices.
    at: f32,
    target: i32,
    /// What the carousel showed last, to center it again on a new list.
    shown_key: String,
    /// Wheel movement not yet a whole card on the carousel, or a percent.
    wheel: f32,
    volume_wheel: f32,
    /// What the left column shows: an album's or a playlist's uri.
    selected: String,
    query: String,
    sent: String,
    edited: Option<Instant>,
    devices_open: bool,
    sleep: Option<(u64, Instant)>,
    last_poll: Option<Instant>,
    polled_title: String,
    /// The volume set here, and when; and what was last sent, and when.
    volume_set: Option<(u8, Instant)>,
    volume_sent: Option<(u8, Instant)>,
    dragging_volume: bool,
    /// An album picked in the search, to bring to the middle once its
    /// artist's albums are on the carousel.
    want_center: Option<String>,
    /// The album whose songs were last asked for.
    album_asked: String,
    /// The lists' places, and what for.
    left: Scroll,
    album_scrolled: String,
    right: Scroll,
    pages: HashMap<Page, Scroll>,
    search_scroll: Scroll,
    results_for: String,
    /// Moving the playlists around; the one dragged, by index.
    reorder: bool,
    dragged: Option<usize>,
    /// A new order of the playlists for the settings to keep.
    new_order: Option<Vec<String>>,
    /// The playlists' order and the cards' size, from the settings.
    order: Vec<String>,
    prefs_card: f32,
    /// The last move of the mouse or a key.
    active_at: Option<Instant>,
    /// How far everything shows (0..1), and how far the library is open,
    /// after [`Self::wake`].
    awake: f32,
    opened: f32,
    /// The frame whose click was taken: egui may run a frame twice, and a
    /// toggle would then flip back.
    click_frame: Option<u64>,
    /// Where it took clicks last frame.
    hits: Vec<Rect>,
}

/// What a frame's input says, for the parts to share.
#[derive(Clone, Copy)]
struct Input {
    hover: Option<Pos2>,
    click: Option<Pos2>,
    down: bool,
    released: bool,
    pointer: Option<Pos2>,
    wheel: Wheel,
    dt: f32,
}

fn font(px: f32, bold: bool) -> FontId {
    FontId::new(px.round().max(6.0), FontFamily::Name((if bold { BOLD } else { REGULAR }).into()))
}

fn icon_font(px: f32) -> FontId {
    FontId::new(px.round().max(6.0), FontFamily::Name(crate::icons::FONT.into()))
}

fn white(alpha: f32) -> Color32 {
    Color32::from_white_alpha((alpha.clamp(0.0, 1.0) * 255.0) as u8)
}

/// A rounded rect's outline, `n` points per corner, clockwise from the top left.
fn rounded(rect: Rect, radius: f32, n: usize) -> Vec<Pos2> {
    let r = radius.min(rect.width() / 2.0).min(rect.height() / 2.0);
    let corners = [
        (Pos2::new(rect.left() + r, rect.top() + r), std::f32::consts::PI),
        (Pos2::new(rect.right() - r, rect.top() + r), 1.5 * std::f32::consts::PI),
        (Pos2::new(rect.right() - r, rect.bottom() - r), 0.0),
        (Pos2::new(rect.left() + r, rect.bottom() - r), 0.5 * std::f32::consts::PI),
    ];
    let mut points = Vec::with_capacity(4 * n);
    for (c, start) in corners {
        for i in 0..n {
            let a = start + 0.5 * std::f32::consts::PI * i as f32 / (n - 1) as f32;
            points.push(c + Vec2::angled(a) * r);
        }
    }
    points
}

/// A picture on a rounded rect in card space, placed by `place` (which
/// may turn it in perspective) as a fine grid, so it bends true and
/// doesn't zigzag the way a few big triangles would.
fn picture_shape(rect: Rect, radius: f32, place: &dyn Fn(Pos2) -> Pos2, color: Color32, texture: TextureId) -> Mesh {
    const N: u32 = 16;
    let r = radius.min(rect.width() / 2.0).min(rect.height() / 2.0);
    let inner = rect.shrink(r);
    let mut mesh = Mesh::with_texture(texture);
    for j in 0..=N {
        for i in 0..=N {
            let mut p = Pos2::new(
                rect.left() + rect.width() * i as f32 / N as f32,
                rect.top() + rect.height() * j as f32 / N as f32,
            );
            // Into the rounded corner, where the grid sticks out of it.
            let c = Pos2::new(p.x.clamp(inner.left(), inner.right()), p.y.clamp(inner.top(), inner.bottom()));
            let (dx, dy) = (p.x - c.x, p.y - c.y);
            if dx != 0.0 && dy != 0.0 {
                let d = Vec2::new(dx, dy);
                if d.length() > r {
                    p = c + d.normalized() * r;
                }
            }
            let uv = Pos2::new((p.x - rect.left()) / rect.width(), (p.y - rect.top()) / rect.height());
            mesh.vertices.push(egui::epaint::Vertex { pos: place(p), uv, color });
        }
    }
    for j in 0..N {
        for i in 0..N {
            let a = j * (N + 1) + i;
            mesh.add_triangle(a, a + 1, a + N + 2);
            mesh.add_triangle(a, a + N + 2, a + N + 1);
        }
    }
    mesh
}

/// A rounded rect in card space, placed by `place` (which may turn it in
/// perspective), filled with `color` or, given `texture`, the picture.
fn card_shape(rect: Rect, radius: f32, place: &dyn Fn(Pos2) -> Pos2, color: Color32, texture: Option<TextureId>) -> Mesh {
    let mut mesh = texture.map_or_else(Mesh::default, Mesh::with_texture);
    // Without a picture the mesh is plain color, from the atlas's white texel.
    let uv = |p: Pos2| match texture {
        Some(_) => Pos2::new((p.x - rect.left()) / rect.width(), (p.y - rect.top()) / rect.height()),
        None => egui::epaint::WHITE_UV,
    };
    let center = rect.center();
    mesh.vertices.push(egui::epaint::Vertex { pos: place(center), uv: uv(center), color });
    let outline = rounded(rect, radius, 8);
    for p in &outline {
        mesh.vertices.push(egui::epaint::Vertex { pos: place(*p), uv: uv(*p), color });
    }
    let n = outline.len() as u32;
    for i in 0..n {
        mesh.add_triangle(0, 1 + i, 1 + (i + 1) % n);
    }
    mesh
}

/// Where the library's parts go in `rect`, clear of the bar.
struct Layout {
    u: f32,
    field: Rect,
    /// The songs of what's picked.
    left: Option<Rect>,
    /// What comes next, when there's room for three columns.
    right: Option<Rect>,
    /// The tabs over the middle, and the page under them.
    tabs: Rect,
    page: Rect,
}

impl Layout {
    fn new(rect: Rect, bar: Rect, u: f32) -> Self {
        let margin = 24.0 * u;
        // Below the title bar, which comes down over the top of the window.
        let top = rect.top() + 44.0 * u;
        let field = Rect::from_min_size(
            Pos2::new(rect.center().x - (rect.width() - 2.0 * margin).min(600.0 * u) / 2.0, top),
            Vec2::new((rect.width() - 2.0 * margin).min(600.0 * u), 46.0 * u),
        );
        let body = Rect::from_min_max(
            Pos2::new(rect.left() + margin, field.bottom() + 20.0 * u),
            Pos2::new(rect.right() - margin, bar.top() - 20.0 * u),
        );
        let side = (rect.width() * 0.22).clamp(250.0 * u, 360.0 * u).min(body.width() * 0.4);
        let gap = 20.0 * u;
        let column = |left: f32| Rect::from_min_max(Pos2::new(left, body.top()), Pos2::new(left + side, body.bottom()));
        let (left, right, middle) = if body.width() - 2.0 * (side + gap) >= 420.0 * u {
            let l = column(body.left());
            let r = column(body.right() - side);
            (Some(l), Some(r), Rect::from_min_max(Pos2::new(l.right() + gap, body.top()), Pos2::new(r.left() - gap, body.bottom())))
        } else if body.width() - side - gap >= 320.0 * u {
            let l = column(body.left());
            (Some(l), None, Rect::from_min_max(Pos2::new(l.right() + gap, body.top()), body.max))
        } else {
            (None, None, body)
        };
        let tabs = Rect::from_min_size(middle.min, Vec2::new(middle.width(), 36.0 * u));
        let page = Rect::from_min_max(Pos2::new(middle.left(), tabs.bottom() + 12.0 * u), middle.max);
        Self { u, field, left, right, tabs, page }
    }
}

impl Library {
    /// The library, open from the start or not.
    pub fn opened(open: bool) -> Self {
        Self { open, ..Self::default() }
    }

    /// Notes the mouse and the keys; call once a frame, before the rest.
    pub fn wake(&mut self, ctx: &egui::Context) {
        let active = ctx.input(|i| {
            i.pointer.delta() != Vec2::ZERO
                || i.pointer.any_down()
                || i.events.iter().any(|e| matches!(e, egui::Event::MouseWheel { .. }))
                || typing_in(i)
        });
        if active || self.active_at.is_none() {
            self.active_at = Some(Instant::now());
        }
        let on = self.active_at.is_some_and(|t| t.elapsed() < self.idle());
        self.awake = ctx.animate_bool_with_time(egui::Id::new("ozbeat-library-awake"), on, FADE);
        self.opened = ctx.animate_bool_with_time(egui::Id::new("ozbeat-library-open"), self.open, 0.25);
        if self.awake == 0.0 {
            // Hidden, nothing of it stays open or typed into.
            self.devices_open = false;
            ctx.memory_mut(|m| m.surrender_focus(egui::Id::new(SEARCH_ID)));
        }
    }

    fn idle(&self) -> Duration {
        IDLE
    }

    /// How far the library covers the style (0..1): the style fades back
    /// under it the way it does under the settings.
    pub fn covering(&self) -> f32 {
        self.opened * self.awake
    }

    /// Whether a while has gone by without the mouse or keys: the cursor
    /// hides then too.
    pub fn resting(&self) -> bool {
        self.active_at.is_some_and(|t| t.elapsed() >= self.idle())
    }

    /// Whether the open library takes the arrows and Enter (for the
    /// carousel), also while it's hidden: the first key only brings it back.
    pub fn takes_keys(&self) -> bool {
        self.open
    }

    /// Whether `p` is on the library or the bar, so a click there doesn't
    /// count for what lies under them too.
    pub fn under(&self, p: Pos2) -> bool {
        self.hits.iter().any(|r| r.contains(p))
    }

    pub fn close(&mut self) {
        self.open = false;
        self.devices_open = false;
    }

    /// Not drawn this frame (a panel or the styles are up): nothing of it
    /// takes clicks.
    pub fn hide(&mut self) {
        self.hits.clear();
        self.devices_open = false;
    }

    pub fn toggle(&mut self, ctx: &egui::Context) {
        self.open = !self.open;
        self.devices_open = false;
        self.active_at = Some(Instant::now());
        if self.open {
            // Fresh each time it opens.
            self.playlists_asked = false;
            self.queue_asked = None;
            if self.home_asked.is_some_and(|t| t.elapsed() > HOME_STALE) {
                self.home_asked = None;
            }
        } else {
            ctx.memory_mut(|m| m.surrender_focus(egui::Id::new(SEARCH_ID)));
            self.reorder = false;
        }
    }

    /// A new order of the playlists, once, for the settings to keep.
    pub fn take_order(&mut self) -> Option<Vec<String>> {
        self.new_order.take()
    }

    /// Esc: clears the search first, then closes the library. Returns
    /// whether there was anything for it to do.
    pub fn escape(&mut self, ctx: &egui::Context) -> bool {
        if !self.open {
            return false;
        }
        if !self.query.is_empty() {
            self.clear_search(ctx);
        } else {
            self.toggle(ctx);
        }
        true
    }

    fn clear_search(&mut self, ctx: &egui::Context) {
        self.query.clear();
        self.sent.clear();
        self.edited = None;
        self.filter = Filter::All;
        ctx.memory_mut(|m| m.surrender_focus(egui::Id::new(SEARCH_ID)));
    }

    /// Asks Spotify what plays, every few seconds and right when the song changes.
    pub fn poll(&mut self, spotify: &Spotify, title: &str) {
        if spotify.status() != Status::Ready {
            return;
        }
        if title != self.polled_title || self.last_poll.is_none_or(|t| t.elapsed() > POLL) {
            self.polled_title = title.to_owned();
            self.last_poll = Some(Instant::now());
            spotify.send(Cmd::Poll);
        }
    }

    /// A cover's texture, asked for when it isn't here yet.
    fn cover(&self, spotify: &Spotify, url: Option<&String>) -> Option<TextureId> {
        let url = url?;
        match self.covers.get(url) {
            Some(t) => Some(t.id()),
            None => {
                spotify.want_cover(url);
                None
            }
        }
    }

    /// Draws the library (when open) and the player bar (when `bar`).
    /// Returns a player button pressed while Spotify doesn't play, which
    /// the app carries out the way its other buttons do.
    pub fn draw(&mut self, ui: &mut egui::Ui, v: &View, spotify: &Spotify, bar: bool) -> Option<Action> {
        let started = Instant::now();
        let uploads_before = self.covers.len();
        let action = self.draw_inner(ui, v, spotify, bar);
        if std::env::var_os("OZBEAT_PROFILE").is_some() {
            let took = started.elapsed();
            let gap = ui.ctx().input(|i| i.unstable_dt);
            if gap > 0.025 {
                eprintln!("FRAME GAP {:.1} ms", gap * 1000.0);
            }
            if took > Duration::from_millis(4) || self.covers.len() != uploads_before {
                eprintln!("library {:.1} ms, covers +{} (total {})", took.as_secs_f64() * 1000.0, self.covers.len() - uploads_before, self.covers.len());
            }
        }
        action
    }

    fn draw_inner(&mut self, ui: &mut egui::Ui, v: &View, spotify: &Spotify, bar: bool) -> Option<Action> {
        let ctx = ui.ctx().clone();
        let rect = v.rect;
        // By the height; a window standing up (a phone) by its width too.
        let u = (rect.height() / 820.0).min(rect.width() / 440.0).clamp(0.65, 2.2) * v.prefs.scale;
        self.hits.clear();
        self.prefs_card = v.prefs.card;
        if self.new_order.is_none() && self.dragged.is_none() && self.order != v.prefs.order {
            self.order = v.prefs.order.clone();
        }

        // Fresh covers, and what Spotify says.
        let (status, error) = {
            let mut sh = spotify.shared.lock().unwrap();
            // A few a frame: each is an upload with its mipmaps, and a
            // page of them at once would hold the frame up.
            let take = sh.images.len().min(3);
            for (url, image) in sh.images.drain(..take) {
                // Mipmapped: turned away on the carousel a cover is drawn far
                // smaller than it is, and plain filtering would shimmer.
                let options = egui::TextureOptions { mipmap_mode: Some(egui::TextureFilter::Linear), ..egui::TextureOptions::LINEAR };
                let texture = ctx.load_texture(format!("ozbeat-spotify-{url}"), image, options);
                self.covers.insert(url, texture);
            }
            if sh.version != self.snap_version {
                self.snap_version = sh.version;
                self.snap = Arc::new(Snap {
                    albums: sh.albums.clone(),
                    albums_of: sh.albums_of.clone(),
                    pinned: sh.pinned,
                    album: sh.album.clone(),
                    results: sh.results.clone(),
                    player: sh.player.clone(),
                    devices: sh.devices.clone(),
                    playlists: sh.playlists.clone(),
                    needs_login: sh.needs_login,
                    home: sh.home.clone(),
                    queue: sh.queue.clone(),
                    radio: sh.radio.clone(),
                });
            }
            let error = sh.error.as_ref().filter(|(_, at)| at.elapsed() < ERROR_SHOWN).map(|(e, _)| e.clone());
            (sh.status.clone(), error)
        };
        let snap = self.snap.clone();
        let ready = status == Status::Ready;
        if !ready {
            self.playlists_asked = false;
            self.home_asked = None;
        }
        if ready && self.open {
            if !snap.needs_login && !self.playlists_asked {
                self.playlists_asked = true;
                spotify.send(Cmd::Playlists);
            }
            if self.home_asked.is_none() {
                self.home_asked = Some(Instant::now());
                spotify.send(Cmd::Home);
            }
            if self.queue_asked.is_none_or(|t| t.elapsed() > QUEUE_POLL) {
                self.queue_asked = Some(Instant::now());
                spotify.send(Cmd::Queue);
            }
            // Opened with nothing picked: what plays.
            if self.selected.is_empty()
                && let Some(p) = &snap.player
            {
                let context = if p.context_uri.contains(":playlist:") || p.context_uri.ends_with(":collection") || p.context_uri.contains(":album:") {
                    p.context_uri.clone()
                } else {
                    p.album_uri.clone()
                };
                self.select(spotify, &context);
            }
        }

        let open = self.opened;
        let shown = self.awake;
        // While open, even hidden, a click only brings it back.
        if self.open {
            self.hits.push(rect);
        }
        if shown == 0.0 {
            // Out of sight the carousel goes back to what plays.
            let playing = snap.player.as_ref().map(|p| p.album_uri.as_str()).unwrap_or("");
            if let Some(i) = snap.albums.iter().position(|c| !playing.is_empty() && c.uri == playing) {
                self.target = i as i32;
                self.at = self.target as f32;
            }
            return None;
        }

        let (left_key, right_key, enter, input) = {
            let keys = self.takes_keys() && !ctx.egui_wants_keyboard_input();
            ctx.input(|i| {
                (
                    keys && i.key_pressed(egui::Key::ArrowLeft) && i.modifiers.is_none(),
                    keys && i.key_pressed(egui::Key::ArrowRight) && i.modifiers.is_none(),
                    keys && i.key_pressed(egui::Key::Enter),
                    Input {
                        hover: i.pointer.hover_pos(),
                        click: i.pointer.primary_clicked().then(|| i.pointer.interact_pos().or(i.pointer.press_origin())).flatten(),
                        down: i.pointer.primary_down(),
                        released: i.pointer.primary_released(),
                        pointer: i.pointer.interact_pos(),
                        wheel: Wheel::read(i),
                        dt: i.stable_dt.min(0.1),
                    },
                )
            })
        };
        let mut input = input;
        // A finger lifted is gone, hovering nowhere, in the frame its tap
        // lands (a touch screen): the tap is where it is then.
        input.hover = input.hover.or(input.click);
        let frame = ctx.cumulative_frame_nr();
        input.click = input.click.filter(|_| self.click_frame != Some(frame) && shown > 0.5);
        if input.click.is_some() {
            self.click_frame = Some(frame);
        }

        let bar_rect = {
            let width = (rect.width() * 0.7).max((rect.width() - 56.0 * u).min(760.0 * u)).min(1100.0 * u);
            // Too narrow for one row (a phone standing up): the song on top,
            // the buttons under it.
            let (width, height) = if width < 680.0 * u { (rect.width() - 24.0 * u, 140.0 * u) } else { (width, 74.0 * u) };
            Rect::from_center_size(Pos2::new(rect.center().x, rect.bottom() - 24.0 * u - height / 2.0), Vec2::new(width, height))
        };
        // The glass stands on what's under it: the style, or the library's shade.
        let style_flat = glass::flat(&ctx);
        let mut action = None;

        if open > 0.0 {
            let mut painter = ui.painter().clone();
            painter.multiply_opacity(shown * open);
            painter.rect_filled(rect, 0.0, Color32::from_black_alpha(200));
            glass::set_flat(&ctx, Some(Color32::from_gray(16)));
            let mut lib_input = input;
            if open < 0.5 {
                lib_input.click = None;
            }
            let layout = Layout::new(rect, bar_rect, u);
            self.draw_library(ui, &painter, &layout, v, spotify, &status, &snap, lib_input, (left_key, right_key, enter), shown * open);
        }
        if open > 0.5 {
            glass::set_flat(&ctx, Some(Color32::from_gray(16)));
        } else {
            glass::set_flat(&ctx, style_flat);
        }

        if bar || open > 0.0 {
            let mut painter = ui.painter().clone();
            painter.multiply_opacity(shown * if bar { 1.0 } else { open });
            action = self.draw_bar(&ctx, &painter, bar_rect, u, v, spotify, ready, snap.player.as_ref(), &snap.devices, error.as_deref(), input);
        }
        glass::set_flat(&ctx, style_flat);
        // Gliding lists and the carousel need the next frames.
        if self.left.moving() || self.right.moving() || self.search_scroll.moving() || self.pages.values().any(Scroll::moving) || self.at != self.target as f32 {
            ctx.request_repaint();
        }
        action
    }

    /// Shows `uri`'s songs on the left (an album or a playlist).
    fn select(&mut self, spotify: &Spotify, uri: &str) {
        if uri.is_empty() || uri == self.selected {
            return;
        }
        self.selected = uri.to_owned();
        if uri != self.album_asked {
            self.album_asked = uri.to_owned();
            spotify.send(Cmd::Album(uri.to_owned()));
        }
    }

    /// The search field, the tabs and the page, the songs and the queue.
    #[allow(clippy::too_many_arguments)]
    fn draw_library(
        &mut self,
        ui: &mut egui::Ui,
        painter: &Painter,
        l: &Layout,
        v: &View,
        spotify: &Spotify,
        status: &Status,
        snap: &Snap,
        input: Input,
        keys: (bool, bool, bool),
        opacity: f32,
    ) {
        let u = l.u;
        let ready = *status == Status::Ready;
        let playing_track = snap.player.as_ref().map(|p| p.track_uri.as_str()).unwrap_or("");

        // What the search found, or the page.
        let searching = ready && !self.query.trim().is_empty();
        if searching {
            self.draw_search(painter, l, u, spotify, snap, input);
        } else if ready {
            self.draw_tabs(painter, l, u, spotify, snap, input);
            match self.page {
                Page::Artist => self.draw_artist_page(painter, l, u, v, spotify, snap, input, keys),
                page => self.draw_page(painter, l, u, spotify, snap, page, input),
            }
        } else {
            let text = match status {
                Status::Waiting => "Dokonči přihlášení v prohlížeči…",
                _ => "Propoj Spotify a uvidíš tu svoje playlisty, interprety a mixy",
            };
            painter.text(l.page.center(), Align2::CENTER_CENTER, text, font(16.0 * u, false), white(0.7));
        }

        // The songs of what's picked.
        if let (true, Some(panel)) = (ready, l.left) {
            glass::pane(painter, panel, 22.0 * u, glass::Look::PANEL);
            let shown = snap.album.as_ref().filter(|a| a.uri == self.selected);
            match shown {
                Some(album) => {
                    if let Some(track) = self.draw_album(painter, panel, u, spotify, album, playing_track, v.accent, v.prefs.compact, input) {
                        spotify.send(match track.is_empty() {
                            true => Cmd::Play(album.uri.clone(), Kind::Playlist),
                            false => Cmd::PlayFrom(album.uri.clone(), track),
                        });
                    }
                }
                None => {
                    let text = if self.selected.is_empty() { "Vyber album nebo playlist" } else { "Načítám…" };
                    painter.text(panel.center(), Align2::CENTER_CENTER, text, font(14.0 * u, false), white(0.55));
                }
            }
        }
        // What comes next.
        if let (true, Some(panel)) = (ready, l.right) {
            glass::pane(painter, panel, 22.0 * u, glass::Look::PANEL);
            self.draw_queue(painter, panel, u, spotify, snap, v.accent, input);
        }

        self.draw_field(ui, painter, l, u, spotify, status, input, opacity);
    }

    /// The search field on top, or what's missing for it.
    #[allow(clippy::too_many_arguments)]
    fn draw_field(&mut self, ui: &mut egui::Ui, painter: &Painter, l: &Layout, u: f32, spotify: &Spotify, status: &Status, input: Input, opacity: f32) {
        let ctx = ui.ctx().clone();
        let field = l.field;
        glass::pane(painter, field, field.height() / 2.0, glass::Look::PILL);
        let glass_c = Pos2::new(field.left() + 24.0 * u, field.center().y);
        painter.circle_stroke(glass_c - Vec2::splat(1.5 * u), 6.5 * u, Stroke::new(2.0 * u, white(0.8)));
        painter.line_segment([glass_c + Vec2::splat(3.0 * u), glass_c + Vec2::splat(7.5 * u)], Stroke::new(2.2 * u, white(0.8)));
        let clear_room = if self.query.is_empty() { 0.0 } else { 34.0 * u };
        let text_rect = Rect::from_min_max(Pos2::new(field.left() + 44.0 * u, field.top()), Pos2::new(field.right() - 16.0 * u - clear_room, field.bottom()));
        match status {
            Status::Ready => {
                let edit = egui::TextEdit::singleline(&mut self.query)
                    .id(egui::Id::new(SEARCH_ID))
                    .hint_text("Hledat skladby, interprety, alba, playlisty, podcasty")
                    .font(font(16.0 * u, false))
                    .text_color(Color32::WHITE)
                    .frame(egui::Frame::NONE)
                    .vertical_align(egui::Align::Center)
                    .desired_width(text_rect.width());
                let response = ui
                    .scope(|ui| {
                        ui.multiply_opacity(opacity);
                        ui.put(text_rect, edit)
                    })
                    .inner;
                if response.changed() {
                    self.edited = Some(Instant::now());
                }
                if self.edited.is_some_and(|t| t.elapsed() > SEARCH_DELAY) && self.query.trim() != self.sent {
                    self.sent = self.query.trim().to_owned();
                    self.edited = None;
                    spotify.send(Cmd::Search(self.sent.clone()));
                }
                // A cross to clear it.
                if !self.query.is_empty() {
                    let c = Pos2::new(field.right() - 26.0 * u, field.center().y);
                    let hit = Rect::from_center_size(c, Vec2::splat(30.0 * u));
                    let over = input.hover.is_some_and(|p| hit.contains(p));
                    if over {
                        painter.circle_filled(c, 13.0 * u, white(0.14));
                        ctx.set_cursor_icon(CursorIcon::PointingHand);
                    }
                    let k = 5.0 * u;
                    let stroke = Stroke::new(2.0 * u, white(0.85));
                    painter.line_segment([c + Vec2::new(-k, -k), c + Vec2::new(k, k)], stroke);
                    painter.line_segment([c + Vec2::new(-k, k), c + Vec2::new(k, -k)], stroke);
                    if input.click.is_some_and(|p| hit.contains(p)) {
                        self.clear_search(&ctx);
                    }
                }
            }
            other => {
                let (text, button) = match other {
                    Status::NoClient => ("Vlož Client ID Spotify v nastavení (Ctrl+S)", None),
                    Status::SignedOut => ("Propoj Spotify a hledej, pouštěj alba a měň zařízení", Some("Přihlásit")),
                    Status::Waiting => ("Dokonči přihlášení v prohlížeči…", None),
                    Status::Failed(_) => ("Přihlášení se nepovedlo", Some("Zkusit znovu")),
                    Status::Ready => unreachable!(),
                };
                let mut room = text_rect.width();
                if let Some(label) = button {
                    let galley = painter.layout_no_wrap(label.to_owned(), font(14.0 * u, true), Color32::BLACK);
                    let b = Rect::from_center_size(
                        Pos2::new(field.right() - 6.0 * u - galley.size().x / 2.0 - 14.0 * u, field.center().y),
                        galley.size() + Vec2::new(28.0 * u, 16.0 * u),
                    );
                    room = b.left() - 10.0 * u - text_rect.left();
                    let over = input.hover.is_some_and(|p| b.contains(p));
                    painter.rect_filled(b, b.height() / 2.0, if over { Color32::WHITE } else { GREEN });
                    painter.galley(b.center() - galley.size() / 2.0, galley, Color32::BLACK);
                    if over {
                        ctx.set_cursor_icon(CursorIcon::PointingHand);
                    }
                    if input.click.is_some_and(|p| b.contains(p)) {
                        spotify.send(Cmd::Login);
                    }
                }
                let f = super::fit_font(painter, text, &font(15.0 * u, false), room);
                let text = clipped(painter, text, &f, room);
                painter.text(Pos2::new(text_rect.left(), field.center().y), Align2::LEFT_CENTER, text, f, white(0.7));
            }
        }
    }

    /// The artist's albums on the carousel (or in a grid), the way back to
    /// whoever plays above it.
    #[allow(clippy::too_many_arguments)]
    fn draw_artist_page(&mut self, painter: &Painter, l: &Layout, u: f32, v: &View, spotify: &Spotify, snap: &Snap, input: Input, (left_key, right_key, enter): (bool, bool, bool)) {
        let ctx = painter.ctx().clone();
        let area = l.page;
        // The artist's name, and the way back.
        let name = if snap.albums_of.1.is_empty() { v.np.track.artist.clone().unwrap_or_default() } else { snap.albums_of.1.clone() };
        painter.text(Pos2::new(area.left() + 4.0 * u, area.top() + 14.0 * u), Align2::LEFT_CENTER, &name, font(22.0 * u, true), Color32::WHITE);
        let mut x = area.right();
        // A mix of the artist and, picked from the search, back to whoever plays.
        let artist_id = snap.albums_of.0.clone();
        let mut buttons: Vec<(&str, bool)> = vec![("Pustit mix", true)];
        if snap.pinned {
            buttons.push(("Zpět na to, co hraje", false));
        }
        for (label, mix) in buttons {
            let galley = painter.layout_no_wrap(label.to_owned(), font(13.0 * u, true), if mix { Color32::BLACK } else { Color32::WHITE });
            let b = Rect::from_min_size(Pos2::new(x - galley.size().x - 28.0 * u, area.top()), Vec2::new(galley.size().x + 28.0 * u, 30.0 * u));
            x = b.left() - 8.0 * u;
            let over = input.hover.is_some_and(|p| b.contains(p));
            let fill = match (mix, over) {
                (true, false) => GREEN,
                (true, true) => Color32::WHITE,
                (false, false) => white(0.12),
                (false, true) => white(0.22),
            };
            painter.rect_filled(b, b.height() / 2.0, fill);
            painter.galley(b.center() - galley.size() / 2.0, galley, Color32::WHITE);
            if over {
                ctx.set_cursor_icon(CursorIcon::PointingHand);
            }
            if input.click.is_some_and(|p| b.contains(p)) {
                if mix {
                    if !artist_id.is_empty() {
                        spotify.send(Cmd::Radio(None, artist_id.clone(), snap.albums_of.1.clone()));
                    }
                } else {
                    spotify.send(Cmd::Follow);
                }
            }
        }
        let body = Rect::from_min_max(Pos2::new(area.left(), area.top() + 44.0 * u), area.max);

        // The cards: an artist's albums, or without Spotify the song that plays.
        let fallback;
        let cards: &[Card] = if snap.albums.is_empty() {
            fallback = [Card {
                kind: Kind::Album,
                uri: String::new(),
                title: v.np.track.album.clone().unwrap_or_else(|| v.np.track.title.clone()),
                subtitle: v.np.track.artist.clone().unwrap_or_default(),
                image: None,
                artist_id: String::new(),
                artist: String::new(),
            }];
            &fallback
        } else {
            &snap.albums
        };
        let playing_card = snap.player.as_ref().map(|p| p.album_uri.clone()).unwrap_or_default();

        if !v.prefs.carousel {
            let mut grid_input = input;
            if !input.hover.is_some_and(|p| body.contains(p)) {
                grid_input.wheel = Wheel::default();
            }
            let mut scroll = self.pages.get(&Page::Artist).copied().unwrap_or_default();
            let hit = self.draw_grid(painter, body, u, spotify, cards, &playing_card, v.prefs.card, &mut scroll, grid_input, None);
            self.pages.insert(Page::Artist, scroll);
            if let Some((i, play)) = hit {
                self.activate(&ctx, spotify, &cards[i], play, l.left.is_some());
            }
            return;
        }

        let key = snap.albums_of.0.clone();
        if key != self.shown_key && !cards.is_empty() {
            self.shown_key = key;
            self.target = cards.iter().position(|c| !playing_card.is_empty() && c.uri == playing_card).unwrap_or(0) as i32;
            self.at = self.target as f32;
        }
        if let Some(i) = self.want_center.as_ref().and_then(|w| cards.iter().position(|c| &c.uri == w)) {
            self.target = i as i32;
            self.want_center = None;
        }
        let carousel = Rect::from_min_max(body.min, Pos2::new(body.right(), body.bottom() - 22.0 * u));
        let last = (cards.len() as i32 - 1).max(0);
        if input.hover.is_some_and(|p| carousel.contains(p)) {
            // A notch is a card; a touchpad's points add up to one.
            self.wheel += input.wheel.lines + input.wheel.points / 70.0;
            while self.wheel.abs() >= 1.0 {
                self.target = (self.target + self.wheel.signum() as i32).clamp(0, last);
                self.wheel -= self.wheel.signum();
            }
        } else {
            self.wheel = 0.0;
        }
        self.target = (self.target + right_key as i32 - left_key as i32).clamp(0, last);
        self.at += (self.target as f32 - self.at) * (1.0 - (-input.dt * 11.0).exp());
        if (self.target as f32 - self.at).abs() < 0.002 {
            self.at = self.target as f32;
        }
        // Once the carousel rests, the middle album's songs go on the left.
        if self.at == self.target as f32
            && let Some(card) = cards.get(self.target as usize).filter(|c| !c.uri.is_empty())
        {
            let uri = card.uri.clone();
            self.select(spotify, &uri);
        }
        if let Some(i) = self.draw_carousel(&painter.with_clip_rect(body), spotify, carousel, u, cards, v, input.hover, input.click) {
            if i as i32 == self.target {
                let card = &cards[i];
                if !card.uri.is_empty() {
                    spotify.send(Cmd::Play(card.uri.clone(), card.kind));
                }
            } else {
                self.target = i as i32;
            }
        }
        if enter && let Some(card) = cards.get(self.target as usize).filter(|c| !c.uri.is_empty()) {
            spotify.send(Cmd::Play(card.uri.clone(), card.kind));
        }
        if input.hover.is_some_and(|p| carousel.contains(p)) {
            ctx.set_cursor_icon(CursorIcon::PointingHand);
        }
        // The page dots.
        let dots = cards.len().min(9);
        if dots > 1 {
            let y = body.bottom() - 8.0 * u;
            let lit = (self.target as usize * dots / cards.len()).min(dots - 1);
            for i in 0..dots {
                let x = body.center().x + (i as f32 - (dots - 1) as f32 / 2.0) * 12.0 * u;
                painter.circle_filled(Pos2::new(x, y), 2.6 * u, white(if i == lit { 0.95 } else { 0.3 }));
            }
        }
    }

    /// Does what a card is for: `play` it, or open it (an album's or a
    /// playlist's songs on the left, an artist's albums in the middle).
    fn activate(&mut self, ctx: &egui::Context, spotify: &Spotify, card: &Card, play: bool, has_left: bool) {
        let first_artist = card.artist.split(", ").next().unwrap_or("").to_owned();
        match card.kind {
            Kind::Track => spotify.send(Cmd::Radio(Some((card.uri.clone(), card.title.clone())), card.artist_id.clone(), first_artist)),
            Kind::Mix => spotify.send(Cmd::Radio(None, card.artist_id.clone(), card.artist.clone())),
            Kind::Show | Kind::Episode => spotify.send(Cmd::Play(card.uri.clone(), card.kind)),
            Kind::Album | Kind::Playlist if play || !has_left => {
                spotify.send(Cmd::Play(card.uri.clone(), card.kind));
                self.select(spotify, &card.uri);
            }
            Kind::Album | Kind::Playlist => self.select(spotify, &card.uri),
            Kind::Artist if play => spotify.send(Cmd::Radio(None, card.artist_id.clone(), card.artist.clone())),
            Kind::Artist => {
                spotify.send(Cmd::Artist(card.artist_id.clone(), card.artist.clone()));
                self.page = Page::Artist;
            }
        }
        if !self.query.is_empty() {
            self.clear_search(ctx);
        }
    }

    /// The player bar. Connected, it is Spotify's: its buttons go to
    /// whatever device plays (not to the speaker OZBEAT listens to) and show
    /// its state; without Spotify, or while it doesn't play and something
    /// else here does, they go where the app's other buttons go.
    #[allow(clippy::too_many_arguments)]
    fn draw_bar(
        &mut self,
        ctx: &egui::Context,
        painter: &Painter,
        bar: Rect,
        u: f32,
        v: &View,
        spotify: &Spotify,
        ready: bool,
        player: Option<&Player>,
        devices: &[crate::spotify::Device],
        error: Option<&str>,
        input: Input,
    ) -> Option<Action> {
        let Input { hover, click, .. } = input;
        let mut action = None;
        // Two rows on a narrow screen (see `draw`).
        let stacked = bar.height() > 110.0 * u;
        glass::pane(painter, bar, if stacked { 30.0 * u } else { bar.height() / 2.0 }, glass::Look::PILL);
        self.hits.push(bar);
        if let Some(e) = error {
            painter.text(Pos2::new(bar.center().x, bar.top() - 10.0 * u), Align2::CENTER_BOTTOM, e, font(13.0 * u, false), Color32::from_rgb(255, 150, 140));
        }
        let popup = self.devices_open;
        let down = input.down;
        // A button: lit under the mouse, darker while pressed.
        let button = |c: Pos2, size: f32| {
            let hit = Rect::from_center_size(c, Vec2::splat(size));
            let over = hover.is_some_and(|p| hit.contains(p)) && !popup;
            if over {
                ctx.set_cursor_icon(CursorIcon::PointingHand);
                painter.circle_filled(c, size * 0.48, white(if down { 0.2 } else { 0.09 }));
            }
            (over, over && click.is_some_and(|p| hit.contains(p)))
        };
        let k = 10.0 * u;
        let cy = if stacked { bar.top() + 38.0 * u } else { bar.center().y };
        // The playback buttons' row: the bottom one when stacked, bigger for a finger.
        let (by, step, hit) = if stacked { (bar.bottom() - 40.0 * u, 54.0 * u, 50.0 * u) } else { (cy, 46.0 * u, 42.0 * u) };
        let ink = |over: bool| white(if over { 1.0 } else { 0.85 });
        let local_playing = v.np.state == PlaybackState::Playing;
        let sp = player.filter(|p| ready && (p.playing || !local_playing));
        let playing = sp.map_or(local_playing, |p| p.playing);
        let shuffle = sp.map_or(v.np.shuffle == Some(true), |p| p.shuffle);
        let repeat = sp.map_or(v.np.repeat.unwrap_or(Repeat::Off), |p| p.repeat);
        let mut x = bar.left() + if stacked { 38.0 * u } else { 34.0 * u };
        let icon = if stacked { k * 1.2 } else { k };
        for act in [Action::Shuffle, Action::Previous, Action::PlayPause, Action::Next, Action::Repeat] {
            let c = Pos2::new(x, by);
            if act == Action::PlayPause {
                // The main button, a white disc.
                let r = hit * 0.5;
                let over = hover.is_some_and(|p| p.distance(c) < r) && !popup;
                painter.circle_filled(c, r * if over && down { 0.92 } else { 1.0 }, if over { Color32::WHITE } else { white(0.94) });
                if over {
                    ctx.set_cursor_icon(CursorIcon::PointingHand);
                }
                draw_icon(painter, act, c, icon * 0.95, Color32::BLACK, playing, shuffle, repeat);
                if over && click.is_some_and(|p| p.distance(c) < r) {
                    match sp {
                        Some(_) => spotify.send(Cmd::Playing(!playing)),
                        None => action = Some(act),
                    }
                }
                x += step;
                continue;
            }
            let (over, pressed) = button(c, hit);
            draw_icon(painter, act, c, icon, ink(over), playing, shuffle, repeat);
            if pressed {
                match sp {
                    Some(_) => spotify.send(match act {
                        Action::PlayPause => Cmd::Playing(!playing),
                        Action::Previous => Cmd::Previous,
                        Action::Next => Cmd::Next,
                        Action::Shuffle => Cmd::Shuffle(!shuffle),
                        Action::Repeat => Cmd::Repeat(match repeat {
                            Repeat::Off => Repeat::All,
                            Repeat::All => Repeat::One,
                            Repeat::One => Repeat::Off,
                        }),
                    }),
                    None => action = Some(act),
                }
            }
            x += step;
        }
        let transport_end = x;
        if stacked {
            x = bar.left() + 14.0 * u;
        }

        // The song: cover, titles and where it is.
        let thumb = Rect::from_min_size(Pos2::new(x + 4.0 * u, cy - 25.0 * u), Vec2::splat(50.0 * u));
        let spotify_cover = sp.and_then(|p| self.cover(spotify, p.image.as_ref()));
        match spotify_cover.or(v.cover) {
            Some(cover) => {
                painter.add(card_shape(thumb, 7.0 * u, &|p| p, Color32::WHITE, Some(cover)));
            }
            None => {
                painter.rect_filled(thumb, 7.0 * u, white(0.12));
            }
        }
        let tools = if ready { 4 } else { 2 };
        // Stacked, the volume goes down beside the buttons.
        let tool = 42.0 * u;
        let right_tools = if stacked { (if ready { 3.0 } else { 2.0 }) * tool + 14.0 * u } else { tools as f32 * tool + if ready { 150.0 * u } else { 12.0 * u } };
        let text_left = thumb.right() + 14.0 * u;
        let text_width = (bar.right() - right_tools - text_left).max(60.0 * u);
        // Spotify's own names when it plays: the desktop app tells Windows
        // "playing elsewhere" while a speaker plays.
        let names = sp.filter(|p| !p.title.is_empty());
        let song = names.map_or(v.np.track.title.clone(), |p| p.title.clone());
        let title_font = super::fit_font(painter, &song, &font(16.0 * u, true), text_width);
        let song = clipped(painter, &song, &title_font, text_width);
        painter.text(Pos2::new(text_left, cy - 10.0 * u), Align2::LEFT_BOTTOM, song, title_font, Color32::WHITE);
        let mut second = match names {
            Some(p) => format!("{} — {}", p.artists, p.album),
            None => v.np.track.artist.clone().unwrap_or_default(),
        };
        if let (None, Some(album)) = (names, &v.np.track.album) {
            second = format!("{second} — {album}");
        }
        // Where it plays, so it's clear which device the buttons work.
        let mut second_width = text_width;
        if let Some(device) = sp.map(|p| p.device.as_str()).filter(|d| !d.is_empty()) {
            let device_font = font(12.0 * u, true);
            let device = clipped(painter, device, &device_font, text_width * 0.45);
            let r = painter.text(Pos2::new(text_left + text_width, cy - 8.0 * u), Align2::RIGHT_TOP, device, device_font, GREEN);
            second_width = (r.left() - 10.0 * u - text_left).max(40.0 * u);
        }
        let second_font = super::fit_font(painter, &second, &font(13.5 * u, false), second_width);
        let second = clipped(painter, &second, &second_font, second_width);
        painter.text(Pos2::new(text_left, cy - 8.0 * u), Align2::LEFT_TOP, second, second_font, white(0.62));
        let (at, length) = match sp {
            Some(p) => (p.position(), p.length),
            None => (v.song_position.unwrap_or_default(), v.np.duration.unwrap_or_default()),
        };
        let done = if length.is_zero() { 0.0 } else { (at.as_secs_f32() / length.as_secs_f32()).clamp(0.0, 1.0) };
        let track = Rect::from_min_size(Pos2::new(text_left, cy + 16.0 * u), Vec2::new(text_width, 3.0 * u));
        let seek = track.expand2(Vec2::new(0.0, 8.0 * u));
        let seeking = sp.is_some() && hover.is_some_and(|p| seek.contains(p)) && !popup;
        painter.rect_filled(track, 2.0 * u, white(0.2));
        painter.rect_filled(Rect::from_min_size(track.min, Vec2::new(track.width() * done, track.height())), 2.0 * u, if seeking { GREEN } else { white(0.85) });
        if seeking {
            ctx.set_cursor_icon(CursorIcon::PointingHand);
            painter.circle_filled(Pos2::new(track.left() + track.width() * done, track.center().y), 6.0 * u, Color32::WHITE);
            if let Some(p) = click.filter(|p| seek.contains(*p)) {
                let to = ((p.x - track.left()) / track.width()).clamp(0.0, 1.0);
                spotify.send(Cmd::Seek(length.mul_f32(to)));
            }
        }

        // The library, devices, sleep and volume.
        let mut x = bar.right() - right_tools + 24.0 * u;
        let c = Pos2::new(x, cy);
        let (over, pressed) = button(c, tool);
        painter.text(c, Align2::CENTER_CENTER, BOOKS, icon_font(22.0 * u), if self.open { GREEN } else { ink(over) });
        if pressed {
            self.toggle(ctx);
        }
        x += tool;
        let devices_button = Rect::from_center_size(Pos2::new(x, cy), Vec2::splat(tool));
        if ready {
            let c = Pos2::new(x, cy);
            // Works with its own list open too, to close it.
            let over = hover.is_some_and(|p| devices_button.contains(p));
            let pressed = click.is_some_and(|p| devices_button.contains(p));
            if over {
                ctx.set_cursor_icon(CursorIcon::PointingHand);
                painter.circle_filled(c, tool * 0.48, white(if down { 0.2 } else { 0.09 }));
            }
            draw_devices(painter, c, k, if self.devices_open { GREEN } else { ink(over) });
            if pressed {
                self.devices_open = !self.devices_open;
                if self.devices_open {
                    spotify.send(Cmd::Devices);
                }
            }
            x += tool;
        }

        let c = Pos2::new(x, cy);
        let (over, pressed) = button(c, tool);
        let asleep = self.sleep.map(|(m, at)| Duration::from_secs(m * 60).saturating_sub(at.elapsed()));
        painter.text(c, Align2::CENTER_CENTER, MOON, icon_font(20.0 * u), if asleep.is_some() { GREEN } else { ink(over) });
        if let Some(left) = asleep {
            painter.text(c + Vec2::new(0.0, 20.0 * u), Align2::CENTER_CENTER, format!("{}′", left.as_secs().div_ceil(60)), font(10.0 * u, true), white(0.8));
            if left.is_zero() {
                self.sleep = None;
                if playing {
                    match sp {
                        Some(_) => spotify.send(Cmd::Playing(false)),
                        None => action = Some(Action::PlayPause),
                    }
                }
            }
        }
        if pressed {
            let now = self.sleep.map_or(0, |(m, _)| m);
            let next = SLEEP_STEPS[(SLEEP_STEPS.iter().position(|m| *m == now).map_or(0, |i| i + 1)) % SLEEP_STEPS.len()];
            self.sleep = (next > 0).then(|| (next, Instant::now()));
        }
        x += 34.0 * u;

        // Volume: Spotify's own, when it is known.
        let known = player.and_then(|p| p.volume);
        let fresh = self.volume_set.filter(|(_, at)| at.elapsed() < Duration::from_millis(2500) || self.dragging_volume);
        if let Some(level) = fresh.map(|(l, _)| l).or(known).filter(|_| ready) {
            // Stacked: the rest of the buttons' row, after the buttons.
            let (x, cy, length) = if stacked {
                let left = transport_end;
                (left, by, (bar.right() - 70.0 * u - left - 14.0 * u).max(40.0 * u))
            } else {
                (x, cy, 84.0 * u)
            };
            draw_speaker(painter, Pos2::new(x, cy), k, white(0.85));
            let slider = Rect::from_min_size(Pos2::new(x + 18.0 * u, cy - 2.0 * u), Vec2::new(length, 4.0 * u));
            let grab = slider.expand2(Vec2::new(6.0 * u, 14.0 * u));
            let max = f32::from(v.prefs.volume_max.clamp(5, 100));
            // The slider bends: its first half is the quiet third, where
            // a speaker is loud enough already.
            let to_x = |level: u8| (f32::from(level) / max).clamp(0.0, 1.0).sqrt();
            let from_x = |x: f32| (x.clamp(0.0, 1.0).powi(2) * max).round() as u8;
            let over = hover.is_some_and(|p| grab.contains(p)) && !popup;
            painter.rect_filled(slider, 2.0 * u, white(0.22));
            let fill = slider.width() * to_x(level);
            painter.rect_filled(Rect::from_min_size(slider.min, Vec2::new(fill, slider.height())), 2.0 * u, if over || self.dragging_volume { GREEN } else { Color32::WHITE });
            painter.circle_filled(Pos2::new(slider.left() + fill, slider.center().y), 6.5 * u, Color32::WHITE);
            painter.text(Pos2::new(slider.right() + 10.0 * u, cy), Align2::LEFT_CENTER, format!("{level}%"), font(12.0 * u, true), white(0.75));
            let mut set = None;
            if input.down && !popup && (self.dragging_volume || (over && input.pointer.is_some_and(|p| grab.contains(p)))) {
                self.dragging_volume = true;
                if let Some(p) = input.pointer {
                    set = Some(from_x((p.x - slider.left()) / slider.width()));
                }
            }
            if input.released || !input.down {
                self.dragging_volume = false;
            }
            // The wheel anywhere on the bar: a percent a notch, five with Shift.
            if hover.is_some_and(|p| bar.contains(p)) && input.wheel.any() && !popup {
                self.volume_wheel -= input.wheel.lines + input.wheel.points / 30.0;
                let steps = self.volume_wheel.trunc();
                if steps != 0.0 {
                    self.volume_wheel -= steps;
                    let by = steps as i32 * if input.wheel.shift { 5 } else { 1 };
                    set = Some((i32::from(level) + by).clamp(0, 100) as u8);
                }
            }
            if let Some(new) = set {
                self.volume_set = Some((new, Instant::now()));
            }
            if over {
                ctx.set_cursor_icon(CursorIcon::PointingHand);
            }
        }
        // What was set goes out, not more than a few times a second.
        if let Some((level, _)) = self.volume_set
            && self.volume_sent.is_none_or(|(sent, at)| sent != level && at.elapsed() > Duration::from_millis(120))
        {
            spotify.send(Cmd::Volume(level));
            self.volume_sent = Some((level, Instant::now()));
        }

        // The devices, over the bar.
        if self.devices_open {
            let row = 46.0 * u;
            let list = devices.len().max(1);
            let pane = Rect::from_min_size(
                Pos2::new(bar.right() - 320.0 * u, bar.top() - 14.0 * u - row * list as f32 - 46.0 * u),
                Vec2::new(320.0 * u, row * list as f32 + 46.0 * u),
            );
            glass::pane(painter, pane, 18.0 * u, glass::Look::PANEL);
            self.hits.push(pane);
            painter.text(pane.left_top() + Vec2::new(18.0 * u, 14.0 * u), Align2::LEFT_TOP, "Přehrávat na", font(13.0 * u, true), white(0.6));
            if devices.is_empty() {
                painter.text(pane.left_top() + Vec2::new(18.0 * u, 36.0 * u + row / 2.0), Align2::LEFT_CENTER, "Hledám zařízení…", font(15.0 * u, false), white(0.7));
            }
            for (i, d) in devices.iter().enumerate() {
                let r = Rect::from_min_size(pane.left_top() + Vec2::new(8.0 * u, 36.0 * u + row * i as f32), Vec2::new(pane.width() - 16.0 * u, row));
                let over = hover.is_some_and(|p| r.contains(p));
                if over {
                    painter.rect_filled(r, 10.0 * u, white(0.1));
                    ctx.set_cursor_icon(CursorIcon::PointingHand);
                }
                let color = if d.active { GREEN } else { Color32::WHITE };
                draw_devices(painter, Pos2::new(r.left() + 22.0 * u, r.center().y), k * 0.9, color);
                let name_font = font(15.0 * u, true);
                let name = clipped(painter, &d.name, &name_font, r.width() - 56.0 * u);
                painter.text(Pos2::new(r.left() + 46.0 * u, r.center().y - 1.0 * u), Align2::LEFT_BOTTOM, name, name_font, color);
                let kind = match d.kind.as_str() {
                    "Computer" => "Počítač",
                    "Smartphone" => "Telefon",
                    "Speaker" => "Reproduktor",
                    "TV" => "Televize",
                    other => other,
                };
                painter.text(Pos2::new(r.left() + 46.0 * u, r.center().y + 1.0 * u), Align2::LEFT_TOP, kind, font(12.0 * u, false), white(0.55));
                if click.is_some_and(|p| r.contains(p)) && !d.active {
                    spotify.send(Cmd::Transfer(d.id.clone()));
                    self.devices_open = false;
                }
            }
            // A click anywhere else closes it.
            if click.is_some_and(|p| !pane.contains(p) && !devices_button.contains(p)) {
                self.devices_open = false;
            }
        }
        action
    }

    /// The album's songs in order, the playing one lit. Returns the song clicked.
    #[allow(clippy::too_many_arguments)]
    fn draw_album(
        &mut self,
        painter: &Painter,
        panel: Rect,
        u: f32,
        spotify: &Spotify,
        album: &Album,
        playing: &str,
        accent: Color32,
        compact: bool,
        input: Input,
    ) -> Option<String> {
        let Input { hover, click, .. } = input;
        let pad = 16.0 * u;
        let cover = Rect::from_min_size(panel.min + Vec2::splat(pad), Vec2::splat(56.0 * u));
        match self.cover(spotify, album.image.as_ref()) {
            Some(t) => {
                painter.add(card_shape(cover, 8.0 * u, &|p| p, Color32::WHITE, Some(t)));
            }
            None if album.uri.ends_with(":collection") => {
                painter.rect_filled(cover, 8.0 * u, LIKED);
                painter.text(cover.center(), Align2::CENTER_CENTER, HEART, icon_font(24.0 * u), Color32::WHITE);
            }
            None => {
                painter.rect_filled(cover, 8.0 * u, white(0.1));
            }
        }
        // Play it all, from the top.
        let play_c = Pos2::new(panel.right() - pad - 18.0 * u, cover.center().y);
        let play_over = hover.is_some_and(|p| p.distance(play_c) < 18.0 * u);
        painter.circle_filled(play_c, 18.0 * u, if play_over { Color32::WHITE } else { GREEN });
        draw_icon(painter, Action::PlayPause, play_c, 7.5 * u, Color32::BLACK, false, false, Repeat::Off);
        if play_over {
            painter.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let mut clicked = (play_over && click.is_some_and(|p| p.distance(play_c) < 18.0 * u)).then(String::new);

        let text_left = cover.right() + 12.0 * u;
        let text_width = play_c.x - 26.0 * u - text_left;
        let title = super::fit_font(painter, &album.title, &font(16.0 * u, true), text_width);
        let title_text = clipped(painter, &album.title, &title, text_width);
        painter.text(Pos2::new(text_left, cover.center().y - 1.0 * u), Align2::LEFT_BOTTOM, title_text, title, Color32::WHITE);
        let playlist = album.uri.contains(":playlist:") || album.uri.ends_with(":collection");
        let count = format!("{} skl.", album.rows.len());
        let about = [
            if playlist { "Playlist" } else { "" },
            album.artist.as_str(),
            album.year.as_str(),
            if album.closed { "" } else { count.as_str() },
        ]
        .into_iter()
        .filter(|x| !x.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
        let about_font = super::fit_font(painter, &about, &font(12.5 * u, false), text_width);
        let about = clipped(painter, &about, &about_font, text_width);
        painter.text(Pos2::new(text_left, cover.center().y + 2.0 * u), Align2::LEFT_TOP, about, about_font, white(0.6));
        let line_y = cover.bottom() + 12.0 * u;
        painter.line_segment([Pos2::new(panel.left() + pad, line_y), Pos2::new(panel.right() - pad, line_y)], Stroke::new(1.0, white(0.1)));

        let rows = Rect::from_min_max(Pos2::new(panel.left() + 8.0 * u, line_y + 6.0 * u), Pos2::new(panel.right() - 8.0 * u, panel.bottom() - 10.0 * u));
        if album.closed {
            // Someone else's playlist: Spotify keeps its songs to its owner.
            let text = "Skladby cizích playlistů Spotify aplikacím neukazuje. Pustit ho ale jde.";
            let galley = painter.layout(text.to_owned(), font(14.0 * u, false), white(0.6), rows.width() - 2.0 * pad);
            painter.galley(Pos2::new(rows.left() + pad, rows.top() + 10.0 * u), galley, white(0.6));
            return clicked;
        }
        // Lists from a playlist have each song's cover.
        let thumbs = album.rows.iter().any(|r| r.image.is_some());
        let height = if compact { 34.0 * u } else { 50.0 * u };
        let now = album.rows.iter().position(|r| r.uri == playing);
        if self.album_scrolled != album.uri {
            // A new album: the playing song in sight.
            self.album_scrolled = album.uri.clone();
            self.left.jump(now.map_or(0.0, |i| i as f32 * height - rows.height() / 3.0));
        }
        let wheel = if hover.is_some_and(|p| panel.contains(p)) { input.wheel.px(NOTCH * u) } else { 0.0 };
        self.left.update(wheel, album.rows.len() as f32 * height - rows.height(), input.dt);
        let scroll = self.left.at;
        let clip = painter.with_clip_rect(rows);
        let t = painter.ctx().input(|i| i.time) as f32;
        for (i, row) in album.rows.iter().enumerate() {
            let r = Rect::from_min_size(Pos2::new(rows.left(), rows.top() + i as f32 * height - scroll), Vec2::new(rows.width(), height - 2.0 * u));
            if r.bottom() < rows.top() || r.top() > rows.bottom() {
                continue;
            }
            let lit = Some(i) == now;
            let over = hover.is_some_and(|p| r.contains(p) && rows.contains(p));
            if lit {
                clip.rect_filled(r, 10.0 * u, accent.gamma_multiply(0.28));
            } else if over {
                clip.rect_filled(r, 10.0 * u, white(0.08));
            }
            if over {
                painter.ctx().set_cursor_icon(CursorIcon::PointingHand);
                if click.is_some_and(|p| r.contains(p)) {
                    clicked = Some(row.uri.clone());
                }
            }
            let number = Pos2::new(r.left() + 16.0 * u, r.center().y);
            if lit {
                // Three bars dancing in place of the number.
                for k in 0..3 {
                    let h = (0.35 + 0.65 * (0.5 + 0.5 * (t * (6.0 + k as f32 * 1.7) + k as f32).sin())) * 12.0 * u;
                    let x = number.x + (k as f32 - 1.0) * 4.0 * u;
                    clip.rect_filled(Rect::from_min_max(Pos2::new(x - 1.2 * u, number.y + 6.0 * u - h), Pos2::new(x + 1.2 * u, number.y + 6.0 * u)), 1.0 * u, Color32::WHITE);
                }
            } else {
                clip.text(number, Align2::CENTER_CENTER, format!("{}", i + 1), font(12.5 * u, false), white(0.45));
            }
            let mut left = r.left() + 36.0 * u;
            if thumbs && !compact {
                let thumb = Rect::from_min_size(Pos2::new(left, r.center().y - 19.0 * u), Vec2::splat(38.0 * u));
                match self.cover(spotify, row.image.as_ref()) {
                    Some(t) => {
                        clip.add(card_shape(thumb, 5.0 * u, &|p| p, Color32::WHITE, Some(t)));
                    }
                    None => {
                        clip.rect_filled(thumb, 5.0 * u, white(0.1));
                    }
                }
                left = thumb.right() + 10.0 * u;
            }
            let length = format!("{}:{:02}", row.length.as_secs() / 60, row.length.as_secs() % 60);
            let length = clip.text(Pos2::new(r.right() - 10.0 * u, r.center().y), Align2::RIGHT_CENTER, length, font(12.0 * u, false), white(0.5));
            let width = (length.left() - 12.0 * u - left).max(20.0 * u);
            let single = row.artists == album.artist || compact;
            let name_text = if compact && row.artists != album.artist { format!("{} · {}", row.title, row.artists) } else { row.title.clone() };
            let name_font = font(14.5 * u, true);
            let name = clipped(painter, &name_text, &name_font, width);
            let name_y = if single { r.center().y } else { r.center().y - 1.0 * u };
            let name_align = if single { Align2::LEFT_CENTER } else { Align2::LEFT_BOTTOM };
            clip.text(Pos2::new(left, name_y), name_align, name, name_font, if lit { Color32::WHITE } else { white(0.92) });
            if !single {
                let artist_font = font(12.5 * u, false);
                let artists = clipped(painter, &row.artists, &artist_font, width);
                clip.text(Pos2::new(left, r.center().y + 2.0 * u), Align2::LEFT_TOP, artists, artist_font, white(0.58));
            }
        }
        clicked
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_carousel(&self, painter: &Painter, spotify: &Spotify, area: Rect, u: f32, cards: &[Card], v: &View, hover: Option<Pos2>, click: Option<Pos2>) -> Option<usize> {
        let size = (area.height() * 0.74).min(area.width() * 0.34);
        let card = Rect::from_center_size(Pos2::ZERO, Vec2::new(size, size * 1.27));
        let art = Rect::from_min_size(card.min + Vec2::splat(size * 0.06), Vec2::splat(size * 0.88));
        let mut order: Vec<usize> = (0..cards.len()).filter(|i| (*i as f32 - self.at).abs() < 4.5).collect();
        order.sort_by(|a, b| {
            let da = (*a as f32 - self.at).abs();
            let db = (*b as f32 - self.at).abs();
            db.total_cmp(&da)
        });
        let _ = u;
        let mut clicked = None;
        let mut nearest = f32::MAX;
        for &i in &order {
            let mut shapes = Vec::new();
            let d = i as f32 - self.at;
            let near = d.abs().min(1.0);
            let far = (d.abs() - 1.0).max(0.0);
            let offset = d.signum() * (near * 0.78 + far * 0.5) * size;
            let yaw = -d.signum() * near * 0.62;
            let scale = 1.0 - near * 0.14 - far * 0.06;
            let center = Pos2::new(area.center().x + offset, area.center().y);
            let focal = size * 3.2;
            let place = move |p: Pos2| {
                let z = p.x * yaw.sin();
                let k = focal / (focal + z) * scale;
                center + Vec2::new(p.x * yaw.cos(), p.y) * k
            };
            // Toward the edges of its column a card fades, not cut off.
            let edge = (center.x - area.center().x).abs() + size * 0.6 * scale;
            let room = area.width() / 2.0;
            let fits = ((room - edge) / (size * 0.4)).clamp(0.0, 1.0);
            let alpha = (1.0 - far * 0.35).clamp(0.0, 1.0) * fits;
            if alpha < 0.01 {
                continue;
            }
            let dim = (1.0 - near * 0.25) * alpha;
            // The card's frosted plate, its cover and its titles.
            let plate = Color32::from_rgba_unmultiplied(40, 40, 48, (170.0 * alpha) as u8);
            shapes.push(Shape::mesh(card_shape(card.expand(1.0), size * 0.1, &place, Color32::from_white_alpha((60.0 * alpha) as u8), None)));
            shapes.push(Shape::mesh(card_shape(card, size * 0.1, &place, plate, None)));
            let c = &cards[i];
            let texture = match &c.image {
                // Big in the middle: the sharp version once it's here.
                Some(url) => {
                    let big = crate::spotify::big_cover(url);
                    let sharp = if d.abs() < 1.5 { self.cover(spotify, Some(&big)) } else { None };
                    sharp.or_else(|| self.cover(spotify, c.image.as_ref()))
                }
                None if c.uri.is_empty() => v.cover,
                None => None,
            };
            let tint = Color32::from_gray((255.0 * dim) as u8);
            match texture {
                Some(t) => shapes.push(Shape::mesh(picture_shape(art, size * 0.06, &place, tint, t))),
                None if c.uri.ends_with(":collection") => {
                    let color = Color32::from_rgb(
                        (f32::from(LIKED.r()) * dim) as u8,
                        (f32::from(LIKED.g()) * dim) as u8,
                        (f32::from(LIKED.b()) * dim) as u8,
                    );
                    shapes.push(Shape::mesh(card_shape(art, size * 0.06, &place, color.gamma_multiply(alpha), None)));
                    let k = scale * (1.0 - near * 0.05) * yaw.cos().max(0.3);
                    shapes.push(centered(painter, place(art.center()), &HEART.to_string(), icon_font(size * 0.3 * k), white(dim)));
                }
                None => shapes.push(Shape::mesh(card_shape(art, size * 0.06, &place, Color32::from_white_alpha((25.0 * alpha) as u8), None))),
            }
            let title_at = place(Pos2::new(0.0, art.bottom() + size * 0.08));
            // Titles only on the middle card and its neighbors, as wide as
            // the turned card shows.
            let k = scale * (1.0 - near * 0.05);
            let room = size * 0.86 * k * yaw.cos();
            let text = dim * (1.0 - far * 1.5).clamp(0.0, 1.0);
            if text > 0.01 {
                let title_font = font(size * 0.085 * k, true);
                let title = clipped(painter, &c.title, &title_font, room);
                shapes.push(centered(painter, title_at, &title, title_font, white(text)));
                let sub_at = place(Pos2::new(0.0, art.bottom() + size * 0.18));
                let sub_font = font(size * 0.062 * k, false);
                let sub = clipped(painter, &c.subtitle, &sub_font, room);
                shapes.push(centered(painter, sub_at, &sub, sub_font, white(0.6 * text)));
            }

            let bounds = Rect::from_points(&[place(card.left_top()), place(card.right_top()), place(card.left_bottom()), place(card.right_bottom())]);
            // The nearest card under the click is the one on top.
            if click.is_some_and(|p| bounds.contains(p)) && d.abs() < nearest {
                nearest = d.abs();
                clicked = Some(i);
            }
            if d.abs() < 0.5 && hover.is_some_and(|p| bounds.contains(p)) {
                shapes.push(Shape::mesh(card_shape(card, size * 0.1, &place, Color32::from_white_alpha(14), None)));
            }
            painter.extend(shapes);
        }
        clicked
    }
}

/// Whether the input has something typed or pressed, not just the window's
/// own events.
fn typing_in(i: &egui::InputState) -> bool {
    i.events.iter().any(|e| matches!(e, egui::Event::Key { .. } | egui::Event::Text(_)))
}

/// `text` cut short with an ellipsis to fit `width`.
fn clipped(painter: &Painter, text: &str, font: &FontId, width: f32) -> String {
    // What the font can't draw (emoji in a playlist's name) would be boxes.
    let drawable;
    let text = if painter.fonts_mut(|f| f.has_glyphs(font, text)) {
        text
    } else {
        drawable = painter.fonts_mut(|f| {
            text.chars().filter(|c| c.is_whitespace() || f.has_glyph(font, *c)).collect::<String>().trim().to_owned()
        });
        drawable.as_str()
    };
    let fits = |t: &str| painter.layout_no_wrap(t.to_owned(), font.clone(), Color32::WHITE).size().x <= width;
    if fits(text) {
        return text.to_owned();
    }
    // The longest start that fits with the ellipsis, found by halving: a
    // few layouts, not one per letter.
    let chars: Vec<char> = text.chars().collect();
    let cut = |n: usize| format!("{}…", chars[..n].iter().collect::<String>().trim_end());
    let (mut lo, mut hi) = (0, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if fits(&cut(mid)) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 && !fits(&cut(0)) { String::new() } else { cut(lo) }
}

/// `text` centered on `at`, as a shape to draw later.
fn centered(painter: &Painter, at: Pos2, text: &str, font: FontId, color: Color32) -> Shape {
    let galley = painter.layout_no_wrap(text.to_owned(), font, color);
    Shape::galley(at - galley.size() / 2.0, galley, color)
}

#[allow(clippy::too_many_arguments)]
fn draw_icon(painter: &Painter, action: Action, c: Pos2, k: f32, ink: Color32, playing: bool, shuffle: bool, repeat: Repeat) {
    let stroke = Stroke::new(0.2 * k, ink);
    let p = |x: f32, y: f32| c + Vec2::new(x, y) * k;
    match action {
        Action::PlayPause => {
            if playing {
                for dx in [-0.45, 0.45] {
                    painter.rect_filled(Rect::from_center_size(p(dx, 0.0), Vec2::new(0.42 * k, 1.7 * k)), 0.12 * k, ink);
                }
            } else {
                // A touch right of center, where a triangle looks centered.
                let q = |x: f32, y: f32| p(x + 0.15, y);
                painter.add(Shape::convex_polygon(vec![q(-0.6, -0.95), q(1.0, 0.0), q(-0.6, 0.95)], ink, Stroke::NONE));
            }
        }
        Action::Previous | Action::Next => {
            let dir = if action == Action::Next { 1.0 } else { -1.0 };
            let q = |x: f32, y: f32| p(x * dir, y);
            painter.add(Shape::convex_polygon(vec![q(-0.7, -0.8), q(0.5, 0.0), q(-0.7, 0.8)], ink, Stroke::NONE));
            painter.rect_filled(Rect::from_two_pos(q(0.5, -0.8), q(0.78, 0.8)), 0.08 * k, ink);
        }
        Action::Shuffle => {
            let color = if shuffle { GREEN } else { ink };
            let stroke = Stroke::new(stroke.width, color);
            painter.add(Shape::line(vec![p(-1.0, -0.55), p(-0.4, -0.55), p(0.35, 0.55), p(0.8, 0.55)], stroke));
            painter.add(Shape::line(vec![p(-1.0, 0.55), p(-0.4, 0.55), p(0.35, -0.55), p(0.8, -0.55)], stroke));
            for y in [-0.55, 0.55] {
                painter.add(Shape::convex_polygon(vec![p(0.65, y - 0.3), p(1.05, y), p(0.65, y + 0.3)], color, Stroke::NONE));
            }
        }
        Action::Repeat => {
            let color = if repeat != Repeat::Off { GREEN } else { ink };
            let r = Rect::from_center_size(c, Vec2::new(1.9 * k, 1.2 * k));
            painter.rect_stroke(r, 0.45 * k, Stroke::new(stroke.width, color), egui::StrokeKind::Middle);
            let tip = Pos2::new(r.center().x + 0.2 * k, r.top());
            painter.add(Shape::convex_polygon(vec![tip + Vec2::new(-0.25, -0.35) * k, tip + Vec2::new(0.2, 0.0) * k, tip + Vec2::new(-0.25, 0.35) * k], color, Stroke::NONE));
            if repeat == Repeat::One {
                painter.text(c, Align2::CENTER_CENTER, "1", font(0.95 * k, true), color);
            }
        }
    }
}

/// A screen with a speaker beside it.
fn draw_devices(painter: &Painter, c: Pos2, k: f32, ink: Color32) {
    let stroke = Stroke::new(0.18 * k, ink);
    let screen = Rect::from_min_max(c + Vec2::new(-1.05, -0.8) * k, c + Vec2::new(0.35, 0.35) * k);
    painter.rect_stroke(screen, 0.15 * k, stroke, egui::StrokeKind::Middle);
    painter.line_segment([c + Vec2::new(-0.65, 0.8) * k, c + Vec2::new(-0.05, 0.8) * k], stroke);
    let speaker = Rect::from_min_max(c + Vec2::new(0.55, -0.6) * k, c + Vec2::new(1.1, 0.85) * k);
    painter.rect_filled(speaker, 0.15 * k, ink);
}

fn draw_speaker(painter: &Painter, c: Pos2, k: f32, ink: Color32) {
    let p = |x: f32, y: f32| c + Vec2::new(x, y) * k;
    painter.add(Shape::convex_polygon(vec![p(-0.9, -0.3), p(-0.45, -0.3), p(0.1, -0.85), p(0.1, 0.85), p(-0.45, 0.3), p(-0.9, 0.3)], ink, Stroke::NONE));
    let arc: Vec<Pos2> = (0..=8).map(|i| c + Vec2::new(0.3, 0.0) * k + Vec2::angled(-0.9 + 1.8 * i as f32 / 8.0) * 0.55 * k).collect();
    painter.add(Shape::line(arc, Stroke::new(0.16 * k, ink)));
}
