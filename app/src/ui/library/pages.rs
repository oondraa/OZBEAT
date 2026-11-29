//! The library's middle and right: the tabs, the home page, the grids of
//! playlists, artists and albums, what the search found, and the queue.

use eframe::egui::{self, Align2, Color32, CursorIcon, Painter, Pos2, Rect, Stroke, Vec2};
use mv_core::Repeat;

use super::{
    Filter, GREEN, HEART, Input, LIKED, Layout, Library, NOTCH, Page, Scroll, Snap, Wheel, card_shape, clipped, draw_icon, font, white,
};
use crate::spotify::{Card, Cmd, Kind, Spotify};
use crate::ui::screen::Action;

/// Gaps between a grid's cards, and room under a card for its titles.
const GAP: f32 = 18.0;
const UNDER: f32 = 52.0;

/// The playlists in the user's order: the ones not ordered yet (new
/// ones) first, as Spotify lists them, then the ordered ones.
pub(super) fn ordered(playlists: &[Card], order: &[String]) -> Vec<Card> {
    let rank = |c: &Card| order.iter().position(|u| *u == c.uri);
    let mut out: Vec<Card> = playlists.iter().filter(|c| rank(c).is_none()).cloned().collect();
    let mut known: Vec<&Card> = playlists.iter().filter(|c| rank(c).is_some()).collect();
    known.sort_by_key(|c| rank(c));
    out.extend(known.into_iter().cloned());
    out
}

/// How many cards go in a row of `width`, and how wide each is.
fn columns(width: f32, card: f32, u: f32) -> (usize, f32) {
    let gap = GAP * u;
    let n = ((width + gap) / (card * u + gap)).floor().max(2.0) as usize;
    (n, (width - gap * (n - 1) as f32) / n as f32)
}

/// Input for what's inside `area` only: elsewhere no hover, no click.
fn within(input: Input, area: Rect) -> Input {
    let inside = |p: Option<Pos2>| p.filter(|p| area.contains(*p));
    Input { hover: inside(input.hover), click: inside(input.click), ..input }
}

/// A line of what a card is, under its title.
fn about(card: &Card) -> String {
    match card.kind {
        Kind::Artist => "Interpret".to_owned(),
        Kind::Track => format!("Skladba · {}", card.artist),
        Kind::Album if card.artist.is_empty() => card.subtitle.clone(),
        Kind::Album => format!("{} · {}", card.subtitle, card.artist),
        Kind::Playlist if card.subtitle.is_empty() => "Playlist".to_owned(),
        Kind::Playlist => format!("Playlist · {}", card.subtitle),
        Kind::Show if card.subtitle.is_empty() => "Podcast".to_owned(),
        Kind::Show => format!("Podcast · {}", card.subtitle),
        Kind::Episode => format!("Epizoda · {}", card.subtitle),
        Kind::Mix => card.subtitle.clone(),
    }
}

impl Library {
    /// The tabs over the page; the picked one white with black letters.
    pub(super) fn draw_tabs(&mut self, painter: &Painter, l: &Layout, u: f32, spotify: &Spotify, snap: &Snap, input: Input) {
        let ctx = painter.ctx().clone();
        let artist = if snap.albums_of.1.is_empty() { "Interpret".to_owned() } else { snap.albums_of.1.clone() };
        let tabs = [(Page::Home, "Domů".to_owned()), (Page::Playlists, "Playlisty".to_owned()), (Page::Artists, "Interpreti".to_owned()), (Page::Albums, "Alba".to_owned()), (Page::Artist, artist)];
        let height = 34.0 * u;
        let f = font(14.0 * u, true);
        let mut x = l.tabs.left();
        let y = l.tabs.center().y;
        // The sort button (playlists) keeps its room on the right.
        let right_room = if self.page == Page::Playlists { 110.0 * u } else { 0.0 };
        for (page, label) in tabs {
            let on = self.page == page;
            let room = (l.tabs.right() - right_room - x - 28.0 * u).max(0.0);
            let label = clipped(painter, &label, &f, room.min(200.0 * u));
            if label.is_empty() {
                break;
            }
            let galley = painter.layout_no_wrap(label, f.clone(), if on { Color32::BLACK } else { white(0.88) });
            let b = Rect::from_min_size(Pos2::new(x, y - height / 2.0), Vec2::new(galley.size().x + 28.0 * u, height));
            x = b.right() + 8.0 * u;
            let over = input.hover.is_some_and(|p| b.contains(p));
            let fill = match (on, over) {
                (true, _) => white(0.94),
                (false, true) => white(0.2),
                (false, false) => white(0.09),
            };
            painter.rect_filled(b, height / 2.0, fill);
            painter.galley(b.center() - galley.size() / 2.0, galley, Color32::BLACK);
            if over && !on {
                ctx.set_cursor_icon(CursorIcon::PointingHand);
            }
            if input.click.is_some_and(|p| b.contains(p)) && !on {
                self.page = page;
                self.reorder = false;
                if page == Page::Playlists {
                    self.playlists_asked = false;
                }
                if page == Page::Artist && snap.albums.is_empty() {
                    spotify.send(Cmd::Follow);
                }
            }
        }
        if self.page == Page::Playlists {
            let label = if self.reorder { "Hotovo" } else { "Seřadit" };
            let galley = painter.layout_no_wrap(label.to_owned(), font(13.0 * u, true), if self.reorder { Color32::BLACK } else { Color32::WHITE });
            let b = Rect::from_min_size(Pos2::new(l.tabs.right() - galley.size().x - 28.0 * u, y - 15.0 * u), Vec2::new(galley.size().x + 28.0 * u, 30.0 * u));
            let over = input.hover.is_some_and(|p| b.contains(p));
            let fill = if self.reorder { GREEN } else { white(if over { 0.2 } else { 0.09 }) };
            painter.rect_filled(b, b.height() / 2.0, fill);
            painter.galley(b.center() - galley.size() / 2.0, galley, Color32::WHITE);
            if over {
                ctx.set_cursor_icon(CursorIcon::PointingHand);
            }
            if input.click.is_some_and(|p| b.contains(p)) {
                self.reorder = !self.reorder;
                self.dragged = None;
            }
        }
    }

    /// A page of cards: home, the playlists, the artists, the albums.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_page(&mut self, painter: &Painter, l: &Layout, u: f32, spotify: &Spotify, snap: &Snap, page: Page, input: Input) {
        let ctx = painter.ctx().clone();
        let area = l.page;
        let input = within(input, area);
        let playing = snap.player.as_ref().map(|p| if p.context_uri.is_empty() { p.album_uri.clone() } else { p.context_uri.clone() }).unwrap_or_default();
        let card = self.prefs_card;
        let mut scroll = self.pages.get(&page).copied().unwrap_or_default();
        let playlists = snap.playlists.as_deref().map(|p| ordered(p, &self.order));
        let hit = match page {
            Page::Home => self.draw_home(painter, area, u, spotify, snap, playlists.as_deref(), &playing, &mut scroll, input),
            Page::Playlists => match (&playlists, snap.needs_login) {
                (_, true) => {
                    self.login_prompt(painter, area.center(), u, spotify, "Pro tvoje playlisty se přihlas ke Spotify znovu", input);
                    None
                }
                (None, _) => {
                    loading(painter, area, u, "Načítám tvoje playlisty…");
                    None
                }
                (Some(cards), _) => {
                    let reorder = self.reorder;
                    let hit = self.draw_grid(painter, area, u, spotify, cards, &playing, card, &mut scroll, input, reorder.then_some(cards.as_slice()));
                    hit.map(|(i, play)| (cards[i].clone(), play))
                }
            },
            Page::Artists if snap.home.needs_login => {
                self.login_prompt(painter, area.center(), u, spotify, "Sledované interprety uvidíš po novém přihlášení", input);
                None
            }
            Page::Artists | Page::Albums => {
                let cards = if page == Page::Artists { &snap.home.artists } else { &snap.home.albums };
                match cards {
                    None => {
                        loading(painter, area, u, "Načítám…");
                        None
                    }
                    Some(c) if c.is_empty() => {
                        let text = if page == Page::Artists { "Nesleduješ zatím žádné interprety" } else { "Nemáš uložená žádná alba" };
                        loading(painter, area, u, text);
                        None
                    }
                    Some(cards) => {
                        let hit = self.draw_grid(painter, area, u, spotify, cards, &playing, card, &mut scroll, input, None);
                        hit.map(|(i, play)| (cards[i].clone(), play))
                    }
                }
            }
            Page::Artist => None,
        };
        self.pages.insert(page, scroll);
        if let Some((card, play)) = hit {
            self.activate(&ctx, spotify, &card, play, l.left.is_some());
        }
    }

    /// The home page: what was played, mixes, playlists, artists, albums
    /// and what's new, a row or two of each, scrolling down.
    #[allow(clippy::too_many_arguments)]
    fn draw_home(&mut self, painter: &Painter, area: Rect, u: f32, spotify: &Spotify, snap: &Snap, playlists: Option<&[Card]>, playing: &str, scroll: &mut Scroll, input: Input) -> Option<(Card, bool)> {
        let ctx = painter.ctx().clone();
        let clip = painter.with_clip_rect(area);
        let (cols, cell) = columns(area.width(), self.prefs_card, u);
        let cell_h = cell + UNDER * u;
        let gap = GAP * u;
        let home = &snap.home;
        let sections: [(&str, Option<&[Card]>, usize, Option<Page>); 6] = [
            ("Naposledy hrané", home.recent.as_deref(), 2, None),
            ("Mixy pro tebe", home.mixes.as_deref(), 1, None),
            ("Tvoje playlisty", playlists, 2, Some(Page::Playlists)),
            ("Sledovaní interpreti", home.artists.as_deref(), 1, Some(Page::Artists)),
            ("Uložená alba", home.albums.as_deref(), 1, Some(Page::Albums)),
            ("Novinky na Spotify", home.new.as_deref(), 1, None),
        ];
        let mut y = area.top() - scroll.at;
        let mut hit = None;
        if home.needs_login {
            let c = Pos2::new(area.center().x, y + 26.0 * u);
            self.login_prompt(&clip, c, u, spotify, "Přihlas se znovu: historie, mixy a sledovaní interpreti", input);
            y += 64.0 * u;
        }
        for (title, cards, rows, more) in sections {
            if cards.is_some_and(<[Card]>::is_empty) {
                continue;
            }
            // The heading, and the way to all of it.
            clip.text(Pos2::new(area.left() + 2.0 * u, y + 14.0 * u), Align2::LEFT_CENTER, title, font(21.0 * u, true), Color32::WHITE);
            if let (Some(page), Some(cards)) = (more, cards)
                && cards.len() > cols * rows
            {
                let r = clip.text(Pos2::new(area.right() - 2.0 * u, y + 14.0 * u), Align2::RIGHT_CENTER, "Zobrazit vše", font(13.5 * u, true), white(0.65));
                let r = r.expand(6.0 * u);
                if input.hover.is_some_and(|p| r.contains(p)) {
                    clip.text(Pos2::new(area.right() - 2.0 * u, y + 14.0 * u), Align2::RIGHT_CENTER, "Zobrazit vše", font(13.5 * u, true), Color32::WHITE);
                    ctx.set_cursor_icon(CursorIcon::PointingHand);
                }
                if input.click.is_some_and(|p| r.contains(p)) {
                    self.page = page;
                }
            }
            y += 40.0 * u;
            match cards {
                None => {
                    clip.text(Pos2::new(area.left() + 2.0 * u, y + 10.0 * u), Align2::LEFT_CENTER, "Načítám…", font(14.0 * u, false), white(0.5));
                    y += 40.0 * u;
                }
                Some(cards) => {
                    let shown = cards.len().min(cols * rows);
                    for (i, card) in cards.iter().take(shown).enumerate() {
                        let x = area.left() + (i % cols) as f32 * (cell + gap);
                        let top = y + (i / cols) as f32 * (cell_h + gap);
                        let r = Rect::from_min_size(Pos2::new(x, top), Vec2::new(cell, cell_h));
                        if r.bottom() < area.top() || r.top() > area.bottom() {
                            continue;
                        }
                        if let Some(play) = self.draw_cell(&clip, r, u, spotify, card, playing, input) {
                            hit = Some((card.clone(), play));
                        }
                    }
                    let lines = shown.div_ceil(cols);
                    y += lines as f32 * (cell_h + gap) + 10.0 * u;
                }
            }
        }
        let content = y + scroll.at - area.top();
        let wheel = if input.hover.is_some() { input.wheel.px(NOTCH * u) } else { 0.0 };
        scroll.update(wheel, content - area.height(), input.dt);
        hit
    }

    /// Cards in a grid scrolling down; with `reorder` (the cards, again),
    /// dragged around instead of opened. Returns the card clicked, and
    /// whether on its play button.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_grid(&mut self, painter: &Painter, area: Rect, u: f32, spotify: &Spotify, cards: &[Card], playing: &str, card: f32, scroll: &mut Scroll, input: Input, reorder: Option<&[Card]>) -> Option<(usize, bool)> {
        let (cols, cell) = columns(area.width(), card, u);
        let cell_h = cell + UNDER * u;
        let gap = GAP * u;
        let rows = cards.len().div_ceil(cols);
        let content = rows as f32 * (cell_h + gap) - gap + 8.0 * u;
        let wheel = if input.hover.is_some_and(|p| area.contains(p)) { input.wheel.px(NOTCH * u) } else { 0.0 };
        scroll.update(wheel, content - area.height(), input.dt);
        let clip = painter.with_clip_rect(area);
        let slot_at = |i: usize| {
            Rect::from_min_size(
                Pos2::new(area.left() + (i % cols) as f32 * (cell + gap), area.top() - scroll.at + (i / cols) as f32 * (cell_h + gap)),
                Vec2::new(cell, cell_h),
            )
        };

        if reorder.is_some() {
            // Picked up where pressed; dropped where let go; the others
            // make room as it moves.
            if self.dragged.is_none()
                && input.down
                && let Some(p) = input.pointer.filter(|p| area.contains(*p))
            {
                self.dragged = (0..cards.len()).find(|i| slot_at(*i).contains(p));
            }
            let slot = input.pointer.map(|p| {
                let col = ((p.x - area.left()) / (cell + gap)).floor().clamp(0.0, cols as f32 - 1.0) as usize;
                let row = ((p.y - area.top() + scroll.at) / (cell_h + gap)).floor().max(0.0) as usize;
                (row * cols + col).min(cards.len().saturating_sub(1))
            });
            let mut order: Vec<usize> = (0..cards.len()).collect();
            if let (Some(from), Some(to)) = (self.dragged, slot) {
                let moved = order.remove(from);
                order.insert(to, moved);
            }
            for (place, &i) in order.iter().enumerate() {
                let r = slot_at(place);
                if r.bottom() < area.top() || r.top() > area.bottom() {
                    continue;
                }
                let lifted = Some(i) == self.dragged;
                if lifted {
                    clip.rect_stroke(r.expand(4.0 * u), 12.0 * u, Stroke::new(2.0 * u, GREEN), egui::StrokeKind::Outside);
                }
                self.draw_cell(&clip, r, u, spotify, &cards[i], playing, Input { hover: None, click: None, ..input });
                // A grip, to show they move.
                let c = Pos2::new(r.right() - 16.0 * u, r.top() + 16.0 * u);
                clip.circle_filled(c, 13.0 * u, Color32::from_black_alpha(160));
                for dy in [-4.0, 0.0, 4.0] {
                    clip.line_segment([c + Vec2::new(-5.0, dy) * u, c + Vec2::new(5.0, dy) * u], Stroke::new(1.6 * u, Color32::WHITE));
                }
            }
            if input.hover.is_some_and(|p| area.contains(p)) {
                painter.ctx().set_cursor_icon(if self.dragged.is_some() { CursorIcon::Grabbing } else { CursorIcon::Grab });
            }
            // Near the top or bottom while dragging, the grid scrolls.
            if self.dragged.is_some()
                && let Some(p) = input.pointer
            {
                let edge = 50.0 * u;
                let by = if p.y < area.top() + edge { -12.0 * u } else if p.y > area.bottom() - edge { 12.0 * u } else { 0.0 };
                if by != 0.0 {
                    scroll.update(by, content - area.height(), input.dt);
                    painter.ctx().request_repaint();
                }
            }
            if !input.down
                && let Some(from) = self.dragged.take()
            {
                let to = slot.unwrap_or(from);
                if to != from {
                    let mut uris: Vec<String> = cards.iter().map(|c| c.uri.clone()).collect();
                    let moved = uris.remove(from);
                    uris.insert(to, moved);
                    self.order = uris.clone();
                    self.new_order = Some(uris);
                }
            }
            return None;
        }

        let mut hit = None;
        for (i, c) in cards.iter().enumerate() {
            let r = slot_at(i);
            if r.bottom() < area.top() || r.top() > area.bottom() {
                continue;
            }
            if let Some(play) = self.draw_cell(&clip, r, u, spotify, c, playing, input) {
                hit = Some((i, play));
            }
        }
        hit
    }

    /// One card: its cover (round for an artist), its titles under it,
    /// a play button over the cover under the mouse. Returns a click, and
    /// whether on the play button.
    #[allow(clippy::too_many_arguments)]
    fn draw_cell(&self, painter: &Painter, r: Rect, u: f32, spotify: &Spotify, card: &Card, playing: &str, input: Input) -> Option<bool> {
        let art = Rect::from_min_size(r.min, Vec2::splat(r.width()));
        let round = card.kind == Kind::Artist;
        let radius = if round { art.width() / 2.0 } else { 10.0 * u };
        let over = input.hover.is_some_and(|p| r.contains(p));
        if over {
            painter.rect_filled(r.expand(8.0 * u), 14.0 * u, white(0.07));
        }
        match self.cover(spotify, card.image.as_ref()) {
            Some(t) => {
                painter.add(card_shape(art, radius, &|p| p, Color32::WHITE, Some(t)));
            }
            None if card.uri.ends_with(":collection") => {
                painter.rect_filled(art, radius, LIKED);
                painter.text(art.center(), Align2::CENTER_CENTER, HEART, super::icon_font(art.width() * 0.3), Color32::WHITE);
            }
            None => {
                painter.rect_filled(art, radius, white(0.08));
            }
        }
        if card.kind == Kind::Mix {
            // A band over the picture, the way Spotify marks its mixes.
            let band = Rect::from_min_max(Pos2::new(art.left(), art.bottom() - art.height() * 0.2), art.max);
            painter.rect_filled(band, egui::CornerRadius { sw: radius as u8, se: radius as u8, ..Default::default() }, GREEN.gamma_multiply(0.92));
            let name = clipped(painter, &card.artist, &font(14.0 * u, true), band.width() - 16.0 * u);
            painter.text(band.left_center() + Vec2::new(10.0 * u, 0.0), Align2::LEFT_CENTER, name, font(14.0 * u, true), Color32::BLACK);
        }
        let lit = !playing.is_empty() && card.uri == playing;
        let title_font = font(14.5 * u, true);
        let title = clipped(painter, &card.title, &title_font, r.width());
        painter.text(Pos2::new(r.left(), art.bottom() + 10.0 * u), Align2::LEFT_TOP, title, title_font, if lit { GREEN } else { Color32::WHITE });
        let sub_font = font(12.5 * u, false);
        let sub = clipped(painter, &about(card), &sub_font, r.width());
        painter.text(Pos2::new(r.left(), art.bottom() + 30.0 * u), Align2::LEFT_TOP, sub, sub_font, white(0.58));

        // The play button, over the cover's corner.
        let pc = Pos2::new(art.right() - 30.0 * u, art.bottom() - 30.0 * u);
        let pr = 23.0 * u;
        let on_play = input.hover.is_some_and(|p| p.distance(pc) < pr);
        if over {
            painter.circle_filled(pc + Vec2::new(0.0, 2.0 * u), pr + 1.0 * u, Color32::from_black_alpha(110));
            painter.circle_filled(pc, pr * if on_play { 1.08 } else { 1.0 }, GREEN);
            draw_icon(painter, Action::PlayPause, pc, 8.5 * u, Color32::BLACK, false, false, Repeat::Off);
            painter.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let click = input.click.filter(|p| r.contains(*p))?;
        Some(click.distance(pc) < pr || !card.kind.has_songs() && card.kind != Kind::Artist)
    }

    /// Asks to sign in again, for what the old sign-in didn't allow.
    pub(super) fn login_prompt(&self, painter: &Painter, c: Pos2, u: f32, spotify: &Spotify, text: &str, input: Input) {
        let galley = painter.layout_no_wrap(text.to_owned(), font(14.0 * u, false), white(0.8));
        let label = painter.layout_no_wrap("Přihlásit".to_owned(), font(14.0 * u, true), Color32::BLACK);
        let b_size = label.size() + Vec2::new(28.0 * u, 16.0 * u);
        let width = galley.size().x + 12.0 * u + b_size.x;
        let pill = Rect::from_center_size(c, Vec2::new(width + 24.0 * u, b_size.y + 12.0 * u));
        crate::glass::pane(painter, pill, pill.height() / 2.0, crate::glass::Look::PILL);
        painter.galley(Pos2::new(pill.left() + 18.0 * u, c.y - galley.size().y / 2.0), galley, white(0.8));
        let b = Rect::from_min_size(Pos2::new(pill.right() - 6.0 * u - b_size.x, c.y - b_size.y / 2.0), b_size);
        let over = input.hover.is_some_and(|p| b.contains(p));
        painter.rect_filled(b, b.height() / 2.0, if over { Color32::WHITE } else { GREEN });
        painter.galley(b.center() - label.size() / 2.0, label, Color32::BLACK);
        if over {
            painter.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if input.click.is_some_and(|p| b.contains(p)) {
            spotify.send(Cmd::Login);
        }
    }

    /// What the search found: the filters on top, under them the best
    /// match beside the first songs and a row of each kind, or all of one.
    pub(super) fn draw_search(&mut self, painter: &Painter, l: &Layout, u: f32, spotify: &Spotify, snap: &Snap, input: Input) {
        let ctx = painter.ctx().clone();
        // The filters.
        let filters = [
            (Filter::All, "Vše"),
            (Filter::Tracks, "Skladby"),
            (Filter::Artists, "Interpreti"),
            (Filter::Albums, "Alba"),
            (Filter::Playlists, "Playlisty"),
            (Filter::Podcasts, "Podcasty"),
        ];
        let height = 32.0 * u;
        let mut x = l.tabs.left();
        for (filter, label) in filters {
            let on = self.filter == filter;
            let galley = painter.layout_no_wrap(label.to_owned(), font(13.5 * u, true), if on { Color32::BLACK } else { white(0.88) });
            let b = Rect::from_min_size(Pos2::new(x, l.tabs.center().y - height / 2.0), Vec2::new(galley.size().x + 26.0 * u, height));
            if b.right() > l.tabs.right() {
                break;
            }
            x = b.right() + 8.0 * u;
            let over = input.hover.is_some_and(|p| b.contains(p));
            painter.rect_filled(b, height / 2.0, if on { white(0.94) } else { white(if over { 0.2 } else { 0.09 }) });
            painter.galley(b.center() - galley.size() / 2.0, galley, Color32::BLACK);
            if over && !on {
                ctx.set_cursor_icon(CursorIcon::PointingHand);
            }
            if input.click.is_some_and(|p| b.contains(p)) && !on {
                self.filter = filter;
                self.search_scroll.jump(0.0);
            }
        }

        let area = l.page;
        let input = within(input, area);
        let Some(found) = snap.results.as_ref().filter(|f| f.query == self.sent && !self.sent.is_empty()) else {
            loading(painter, area, u, "Hledám…");
            return;
        };
        if self.results_for != found.query {
            self.results_for = found.query.clone();
            self.search_scroll.jump(0.0);
        }
        if found.is_empty() {
            loading(painter, area, u, &format!("Na „{}“ se nic nenašlo", found.query));
            return;
        }
        let playing = snap.player.as_ref().map(|p| p.track_uri.clone()).unwrap_or_default();
        let mut scroll = self.search_scroll;
        let card = self.prefs_card;
        let podcasts: Vec<Card> = found.shows.iter().chain(&found.episodes).cloned().collect();
        let hit = match self.filter {
            Filter::All => self.draw_search_all(painter, area, u, spotify, found, &podcasts, &playing, &mut scroll, input),
            Filter::Tracks => self.draw_tracks(painter, area, u, spotify, &found.tracks, &playing, &mut scroll, input, true).map(|i| (found.tracks[i].clone(), true)),
            filter => {
                let cards = match filter {
                    Filter::Artists => &found.artists,
                    Filter::Albums => &found.albums,
                    Filter::Playlists => &found.playlists,
                    _ => &podcasts,
                };
                self.draw_grid(painter, area, u, spotify, cards, &playing, card, &mut scroll, input, None).map(|(i, play)| (cards[i].clone(), play))
            }
        };
        self.search_scroll = scroll;
        if let Some((card, play)) = hit {
            self.activate(&ctx, spotify, &card, play, l.left.is_some());
        }
    }

    /// The search's first page: the best match big beside the first songs,
    /// then a row of artists, albums, playlists and podcasts.
    #[allow(clippy::too_many_arguments)]
    fn draw_search_all(&mut self, painter: &Painter, area: Rect, u: f32, spotify: &Spotify, found: &crate::spotify::Found, podcasts: &[Card], playing: &str, scroll: &mut Scroll, input: Input) -> Option<(Card, bool)> {
        let ctx = painter.ctx().clone();
        let clip = painter.with_clip_rect(area);
        let mut hit = None;
        let mut y = area.top() - scroll.at;
        let wide = area.width() > 620.0 * u;
        let top_w = if wide { (area.width() * 0.4).min(380.0 * u) } else { area.width() };
        let top_h = 230.0 * u;
        if let Some(top) = &found.top {
            clip.text(Pos2::new(area.left() + 2.0 * u, y + 14.0 * u), Align2::LEFT_CENTER, "Nejlepší výsledek", font(21.0 * u, true), Color32::WHITE);
            let r = Rect::from_min_size(Pos2::new(area.left(), y + 40.0 * u), Vec2::new(top_w, top_h));
            let over = input.hover.is_some_and(|p| r.contains(p));
            clip.rect_filled(r, 16.0 * u, white(if over { 0.13 } else { 0.08 }));
            let art = Rect::from_min_size(r.min + Vec2::splat(20.0 * u), Vec2::splat(104.0 * u));
            let radius = if top.kind == Kind::Artist { art.width() / 2.0 } else { 8.0 * u };
            match self.cover(spotify, top.image.as_ref()) {
                Some(t) => {
                    clip.add(card_shape(art, radius, &|p| p, Color32::WHITE, Some(t)));
                }
                None => {
                    clip.rect_filled(art, radius, white(0.1));
                }
            }
            // Clear of the play button in the corner.
            let room = r.width() - 40.0 * u - 66.0 * u;
            let title_font = super::super::fit_font(&clip, &top.title, &font(30.0 * u, true), room);
            let title = clipped(&clip, &top.title, &title_font, room);
            clip.text(Pos2::new(r.left() + 20.0 * u, art.bottom() + 16.0 * u), Align2::LEFT_TOP, title, title_font, Color32::WHITE);
            let sub = clipped(&clip, &about(top), &font(14.0 * u, false), r.width() - 110.0 * u);
            clip.text(Pos2::new(r.left() + 20.0 * u, r.bottom() - 26.0 * u), Align2::LEFT_CENTER, sub, font(14.0 * u, false), white(0.65));
            let pc = Pos2::new(r.right() - 40.0 * u, r.bottom() - 40.0 * u);
            let pr = 26.0 * u;
            let on_play = input.hover.is_some_and(|p| p.distance(pc) < pr);
            clip.circle_filled(pc, pr * if on_play { 1.08 } else { 1.0 }, GREEN);
            draw_icon(&clip, Action::PlayPause, pc, 9.5 * u, Color32::BLACK, false, false, Repeat::Off);
            if over {
                ctx.set_cursor_icon(CursorIcon::PointingHand);
            }
            if let Some(p) = input.click.filter(|p| r.contains(*p)) {
                hit = Some((top.clone(), p.distance(pc) < pr || !top.kind.has_songs() && top.kind != Kind::Artist));
            }
            // The first songs beside it (or under it, narrow).
            if !found.tracks.is_empty() {
                let (lx, ly, lw) = if wide { (r.right() + 24.0 * u, y, area.right() - r.right() - 24.0 * u) } else { (area.left(), r.bottom() + 20.0 * u, area.width()) };
                clip.text(Pos2::new(lx + 2.0 * u, ly + 14.0 * u), Align2::LEFT_CENTER, "Skladby", font(21.0 * u, true), Color32::WHITE);
                let list = Rect::from_min_size(Pos2::new(lx, ly + 40.0 * u), Vec2::new(lw, top_h));
                let shown = &found.tracks[..found.tracks.len().min(4)];
                let mut none = Scroll::default();
                let list_input = Input { wheel: Wheel::default(), ..within(input, list) };
                if let Some(i) = self.draw_tracks(&clip, list, u, spotify, shown, playing, &mut none, list_input, false) {
                    hit = Some((shown[i].clone(), true));
                }
            }
            y = r.bottom() + 28.0 * u + if wide { 0.0 } else { top_h + 60.0 * u };
        }
        let (cols, cell) = columns(area.width(), self.prefs_card, u);
        let cell_h = cell + UNDER * u;
        let gap = GAP * u;
        let rows: [(&str, &[Card], Filter); 4] = [
            ("Interpreti", &found.artists, Filter::Artists),
            ("Alba", &found.albums, Filter::Albums),
            ("Playlisty", &found.playlists, Filter::Playlists),
            ("Podcasty", podcasts, Filter::Podcasts),
        ];
        for (title, cards, filter) in rows {
            if cards.is_empty() {
                continue;
            }
            clip.text(Pos2::new(area.left() + 2.0 * u, y + 14.0 * u), Align2::LEFT_CENTER, title, font(21.0 * u, true), Color32::WHITE);
            if cards.len() > cols {
                let r = clip.text(Pos2::new(area.right() - 2.0 * u, y + 14.0 * u), Align2::RIGHT_CENTER, "Zobrazit vše", font(13.5 * u, true), white(0.65)).expand(6.0 * u);
                if input.hover.is_some_and(|p| r.contains(p)) {
                    ctx.set_cursor_icon(CursorIcon::PointingHand);
                }
                if input.click.is_some_and(|p| r.contains(p)) {
                    self.filter = filter;
                    scroll.jump(0.0);
                }
            }
            y += 40.0 * u;
            for (i, card) in cards.iter().take(cols).enumerate() {
                let r = Rect::from_min_size(Pos2::new(area.left() + i as f32 * (cell + gap), y), Vec2::new(cell, cell_h));
                if r.bottom() < area.top() || r.top() > area.bottom() {
                    continue;
                }
                if let Some(play) = self.draw_cell(&clip, r, u, spotify, card, playing, input) {
                    hit = Some((card.clone(), play));
                }
            }
            y += cell_h + gap + 10.0 * u;
        }
        let content = y + scroll.at - area.top();
        let wheel = if input.hover.is_some() { input.wheel.px(NOTCH * u) } else { 0.0 };
        scroll.update(wheel, content - area.height(), input.dt);
        hit
    }

    /// Songs as rows with their covers; returns the one clicked.
    #[allow(clippy::too_many_arguments)]
    fn draw_tracks(&self, painter: &Painter, area: Rect, u: f32, spotify: &Spotify, tracks: &[Card], playing: &str, scroll: &mut Scroll, input: Input, scrolls: bool) -> Option<usize> {
        let height = 56.0 * u;
        if scrolls {
            let wheel = if input.hover.is_some_and(|p| area.contains(p)) { input.wheel.px(NOTCH * u) } else { 0.0 };
            scroll.update(wheel, tracks.len() as f32 * height - area.height(), input.dt);
        }
        let clip = painter.with_clip_rect(area);
        let mut clicked = None;
        for (i, t) in tracks.iter().enumerate() {
            let r = Rect::from_min_size(Pos2::new(area.left(), area.top() + i as f32 * height - scroll.at), Vec2::new(area.width(), height - 4.0 * u));
            if r.bottom() < area.top() || r.top() > area.bottom() {
                continue;
            }
            let over = input.hover.is_some_and(|p| r.contains(p));
            if self.draw_song(&clip, r, u, spotify, &t.title, &t.artist, t.image.as_ref(), t.uri == playing, over) && input.click.is_some_and(|p| r.contains(p)) {
                clicked = Some(i);
            }
        }
        clicked
    }

    /// A song's row: its cover, title and artists, lit if it plays.
    /// Returns whether the mouse is on it.
    #[allow(clippy::too_many_arguments)]
    fn draw_song(&self, painter: &Painter, r: Rect, u: f32, spotify: &Spotify, title: &str, artists: &str, image: Option<&String>, lit: bool, over: bool) -> bool {
        if over {
            painter.rect_filled(r, 10.0 * u, white(0.09));
            painter.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let thumb = Rect::from_min_size(Pos2::new(r.left() + 8.0 * u, r.center().y - 21.0 * u), Vec2::splat(42.0 * u));
        match self.cover(spotify, image) {
            Some(t) => {
                painter.add(card_shape(thumb, 6.0 * u, &|p| p, Color32::WHITE, Some(t)));
            }
            None => {
                painter.rect_filled(thumb, 6.0 * u, white(0.1));
            }
        }
        if over {
            painter.rect_filled(thumb, 6.0 * u, Color32::from_black_alpha(120));
            draw_icon(painter, Action::PlayPause, thumb.center(), 6.5 * u, Color32::WHITE, false, false, Repeat::Off);
        }
        let left = thumb.right() + 12.0 * u;
        let width = r.right() - 10.0 * u - left;
        let title_font = font(14.5 * u, true);
        painter.text(Pos2::new(left, r.center().y - 1.0 * u), Align2::LEFT_BOTTOM, clipped(painter, title, &title_font, width), title_font, if lit { GREEN } else { Color32::WHITE });
        let sub_font = font(12.5 * u, false);
        painter.text(Pos2::new(left, r.center().y + 2.0 * u), Align2::LEFT_TOP, clipped(painter, artists, &sub_font, width), sub_font, white(0.58));
        over
    }

    /// What plays and what comes next, with covers; a click skips to it.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_queue(&mut self, painter: &Painter, panel: Rect, u: f32, spotify: &Spotify, snap: &Snap, accent: Color32, input: Input) {
        let pad = 16.0 * u;
        painter.text(panel.left_top() + Vec2::new(pad, pad), Align2::LEFT_TOP, "Fronta", font(18.0 * u, true), Color32::WHITE);
        let mut top = panel.top() + pad + 30.0 * u;
        if let Some(radio) = &snap.radio {
            let text = clipped(painter, &format!("Mix podle: {radio}"), &font(12.5 * u, true), panel.width() - 2.0 * pad);
            painter.text(Pos2::new(panel.left() + pad, top), Align2::LEFT_TOP, text, font(12.5 * u, true), GREEN);
            top += 22.0 * u;
        }
        let Some(queue) = &snap.queue else {
            painter.text(Pos2::new(panel.left() + pad, top + 10.0 * u), Align2::LEFT_TOP, "Načítám…", font(14.0 * u, false), white(0.5));
            return;
        };
        let rows = Rect::from_min_max(Pos2::new(panel.left() + 8.0 * u, top), Pos2::new(panel.right() - 8.0 * u, panel.bottom() - 10.0 * u));
        let input_in = within(input, rows);
        let height = 56.0 * u;
        let label = 30.0 * u;
        let content = label * 2.0 + height * (1 + queue.next.len()) as f32;
        let wheel = if input.hover.is_some_and(|p| panel.contains(p)) { input.wheel.px(NOTCH * u) } else { 0.0 };
        self.right.update(wheel, content - rows.height(), input.dt);
        let clip = painter.with_clip_rect(rows);
        let mut y = rows.top() - self.right.at;
        clip.text(Pos2::new(rows.left() + 8.0 * u, y + label / 2.0), Align2::LEFT_CENTER, "Teď hraje", font(13.0 * u, true), white(0.6));
        y += label;
        if let Some(now) = &queue.now {
            let r = Rect::from_min_size(Pos2::new(rows.left(), y), Vec2::new(rows.width(), height - 4.0 * u));
            clip.rect_filled(r, 10.0 * u, accent.gamma_multiply(0.25));
            self.draw_song(&clip, r, u, spotify, &now.title, &now.artists, now.image.as_ref(), true, false);
        }
        y += height;
        clip.text(Pos2::new(rows.left() + 8.0 * u, y + label / 2.0), Align2::LEFT_CENTER, "Další", font(13.0 * u, true), white(0.6));
        y += label;
        if queue.next.is_empty() {
            clip.text(Pos2::new(rows.left() + 8.0 * u, y + 10.0 * u), Align2::LEFT_TOP, "Nic dalšího ve frontě", font(13.5 * u, false), white(0.5));
        }
        for (i, row) in queue.next.iter().enumerate() {
            let r = Rect::from_min_size(Pos2::new(rows.left(), y + i as f32 * height), Vec2::new(rows.width(), height - 4.0 * u));
            if r.bottom() < rows.top() || r.top() > rows.bottom() {
                continue;
            }
            let over = input_in.hover.is_some_and(|p| r.contains(p));
            self.draw_song(&clip, r, u, spotify, &row.title, &row.artists, row.image.as_ref(), false, over);
            if over && input_in.click.is_some_and(|p| r.contains(p)) {
                spotify.send(Cmd::SkipTo(i + 1));
            }
        }
    }
}

/// A line in the middle of `area`, for while something comes or there's none.
fn loading(painter: &Painter, area: Rect, u: f32, text: &str) {
    painter.text(area.center(), Align2::CENTER_CENTER, text, font(15.0 * u, false), white(0.6));
}
