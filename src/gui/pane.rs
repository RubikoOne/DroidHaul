//! One file browser pane, used for both the PC and the device: a path bar, a sortable list
//! with checkboxes, and a footer with the selection summary and actions.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Instant, SystemTime};

use eframe::egui::{
    self, Align2, Color32, CursorIcon, Key, Modifiers, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, pos2, vec2,
};
use droidhaul::backend::Entry;

use crate::theme::{self, BODY, Pal, SMALL, clipped_text, font, icon, icon_button, paint_checkbox, semibold};
use crate::worker::FolderSize;

pub const ROW_H: f32 = 30.0;
/// Grid tiles: a thumbnail, the name and the size.
const TILE_W: f32 = 128.0;
const TILE_H: f32 = 150.0;
const THUMB_H: f32 = 96.0;
const HEADER_H: f32 = 44.0;
const COLUMNS_H: f32 = 28.0;
const FOOTER_H: f32 = 48.0;
const CHECK_X: f32 = 20.0;
const ICON_X: f32 = 44.0;
const NAME_X: f32 = 66.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Side {
    Local,
    Device,
}

#[derive(Clone, Debug)]
pub struct Row {
    /// Unique within the folder: a local path or a device object ID.
    pub key: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub hidden: bool,
    pub icon: &'static str,
    /// Shown instead of size and date (free space for drives and storages).
    pub note: String,
    pub entry: Option<Entry>,
    pub path: Option<PathBuf>,
    /// For a search hit: the folders from the open folder down to the one holding it.
    pub rel: Vec<Crumb>,
}

impl Row {
    /// The folder a search hit is in, relative to the open folder ("" when it is right there).
    pub fn location(&self) -> String {
        self.rel.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(" › ")
    }

    pub fn from_entry(e: Entry) -> Row {
        Row {
            key: e.id.clone(),
            name: e.name.clone(),
            is_dir: e.is_dir,
            size: e.size,
            modified: e.modified,
            hidden: e.name.starts_with('.'),
            icon: theme::file_icon(&e.name, e.is_dir),
            note: String::new(),
            entry: Some(e),
            path: None,
            rel: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Crumb {
    pub key: String,
    pub name: String,
}

#[derive(Clone, Copy, PartialEq)]
enum SortBy {
    Name,
    Size,
    Modified,
}

/// What is being dragged between the panes.
#[derive(Clone)]
pub struct DragRows {
    pub from: Side,
    pub rows: Vec<Row>,
}

/// A selection box being dragged out over the list.
struct Marquee {
    /// Where the drag began: x on screen, y measured from the top of the list's contents.
    start: Pos2,
    /// What was selected before (kept when Ctrl or Shift was held).
    base: HashSet<String>,
}

pub enum Action {
    Navigate(Vec<Crumb>),
    Back,
    Forward,
    Up,
    Refresh,
    Open(Row),
    Copy(Vec<Row>),
    /// Copy to the other side, then remove the originals.
    Move(Vec<Row>),
    Delete(Vec<Row>),
    Rename(Row),
    NewFolder,
    Reveal(Row),
    /// Rows dragged in from the other pane; `moving` when Shift was held.
    DropHere { rows: Vec<Row>, into: Option<Row>, moving: bool },
    /// Paste files from the clipboard into a folder row, or the open folder.
    Paste(Option<Row>),
    Focus,
    TypedPath(String),
    /// Put rows on the Windows clipboard (Ctrl+C), or cut them (Ctrl+X).
    ClipCopy(Vec<Row>),
    ClipCut(Vec<Row>),
    /// Add up the size of the folders among these rows.
    MeasureSize(Vec<Row>),
    /// Pin the open folder, or unpin it.
    PinHere,
    UnpinHere,
    /// Pin a folder row.
    PinRow(Row),
    /// Go to, or remove, entry `n` of [`Env::pins`].
    OpenPin(usize),
    RemovePin(usize),
    /// Look for `query` in the open folder and every folder below it.
    Search { req: u64, query: String },
    StopSearch,
    /// Thumbnails wanted for these rows (now on screen in the grid).
    WantThumbs(Vec<Row>),
    /// Switch between the list and the grid of thumbnails.
    SetGrid(bool),
}

/// A search of the open folder and its subfolders; its hits stand in for the folder's rows.
pub struct Search {
    pub req: u64,
    pub query: String,
    pub done: bool,
    pub folders: u64,
    /// The folder's own rows, shown again when the search ends.
    saved: Vec<Row>,
}

/// Searches stop collecting after this many hits.
pub const SEARCH_MAX_HITS: usize = 5000;

/// A pinned or suggested folder, as listed in the pin menu.
pub struct PinView {
    pub label: String,
    /// Where it is, for the tooltip.
    pub detail: String,
    /// Offered by DroidHaul rather than pinned by the user (can't be removed).
    pub suggested: bool,
}

pub struct Placeholder {
    pub icon: &'static str,
    pub title: String,
    pub lines: Vec<String>,
    pub busy: bool,
}

pub struct Env<'a> {
    pub title_icon: &'static str,
    pub root_name: &'a str,
    pub copy_label: String,
    pub move_label: String,
    pub copy_to_right: bool,
    pub other_can_receive: bool,
    pub can_receive: bool,
    pub can_modify: bool,
    pub active: bool,
    pub placeholder: Option<Placeholder>,
    /// An Explorer drag over this pane: `Some(None)` over the list, `Some(Some(key))` over a folder.
    pub external_hover: Option<Option<String>>,
    pub empty_hint: &'a str,
    /// Files on the clipboard can be pasted into this pane.
    pub paste: bool,
    /// Pinned folders first, then suggestions.
    pub pins: Vec<PinView>,
    /// The open folder is pinned.
    pub pinned_here: bool,
    /// (total, free) bytes where this pane's folder is, shown in the footer.
    pub free: Option<(u64, u64)>,
}

pub struct Pane {
    pub side: Side,
    pub crumbs: Vec<Crumb>,
    rows: Vec<Row>,
    view: Vec<usize>,
    pub selected: HashSet<String>,
    cursor: Option<usize>,
    anchor: Option<usize>,
    sort: SortBy,
    ascending: bool,
    filter: String,
    filter_open: bool,
    focus_filter: bool,
    pub show_hidden: bool,
    pub loading: bool,
    loading_since: Instant,
    pub error: Option<String>,
    back: Vec<Vec<Crumb>>,
    forward: Vec<Vec<Crumb>>,
    pub req: u64,
    scroll_to_cursor: bool,
    scroll_offset: f32,
    view_height: f32,
    path_edit: Option<String>,
    /// The path field was just opened and should take the focus.
    focus_path: bool,
    /// A box being dragged out to select rows.
    marquee: Option<Marquee>,
    /// Scroll the list to this offset on the next frame.
    scroll_to: Option<f32>,
    /// Folder rows and the list area as drop targets, from the last frame.
    pub zones: Vec<(Rect, Option<String>)>,
    pub rect: Rect,
    /// Folder sizes asked for in the open folder, by row key.
    sizes: HashMap<String, FolderSize>,
    pub search: Option<Search>,
    search_req: u64,
    /// Showing a grid of thumbnails rather than the list.
    pub grid: bool,
    /// Tiles per grid line, from the last frame (for the arrow keys).
    grid_cols: usize,
    /// Thumbnails by row key: `None` while being made, or when a file has none.
    thumbs: HashMap<String, Option<egui::TextureHandle>>,
}

impl Pane {
    pub fn new(side: Side) -> Pane {
        Pane {
            side,
            crumbs: Vec::new(),
            rows: Vec::new(),
            view: Vec::new(),
            selected: HashSet::new(),
            cursor: None,
            anchor: None,
            sort: SortBy::Name,
            ascending: true,
            filter: String::new(),
            filter_open: false,
            focus_filter: false,
            show_hidden: false,
            loading: false,
            loading_since: Instant::now(),
            error: None,
            back: Vec::new(),
            forward: Vec::new(),
            req: 0,
            scroll_to_cursor: false,
            scroll_offset: 0.0,
            view_height: 0.0,
            path_edit: None,
            focus_path: false,
            marquee: None,
            scroll_to: None,
            zones: Vec::new(),
            rect: Rect::NOTHING,
            sizes: HashMap::new(),
            search: None,
            search_req: 0,
            grid: false,
            grid_cols: 1,
            thumbs: HashMap::new(),
        }
    }

    // -----------------------------------------------------------------------
    // State changes driven by the app

    /// Start showing `crumbs`. Returns the request number the listing must answer to.
    pub fn go(&mut self, crumbs: Vec<Crumb>, remember: bool) -> u64 {
        if remember && crumbs != self.crumbs {
            self.back.push(std::mem::replace(&mut self.crumbs, crumbs));
            self.forward.clear();
        } else {
            self.crumbs = crumbs;
        }
        self.rows.clear();
        self.view.clear();
        self.selected.clear();
        self.cursor = None;
        self.anchor = None;
        self.filter.clear();
        self.filter_open = false;
        self.scroll_offset = 0.0;
        self.sizes.clear();
        self.search = None;
        self.thumbs.clear();
        self.reload()
    }

    /// Ask for the current folder again, keeping rows and selection meanwhile.
    pub fn reload(&mut self) -> u64 {
        self.loading = true;
        self.loading_since = Instant::now();
        self.error = None;
        self.req += 1;
        self.req
    }

    pub fn take_back(&mut self) -> Option<Vec<Crumb>> {
        let prev = self.back.pop()?;
        self.forward.push(std::mem::replace(&mut self.crumbs, prev.clone()));
        Some(prev)
    }

    pub fn take_forward(&mut self) -> Option<Vec<Crumb>> {
        let next = self.forward.pop()?;
        self.back.push(std::mem::replace(&mut self.crumbs, next.clone()));
        Some(next)
    }

    pub fn clear_history(&mut self) {
        self.back.clear();
        self.forward.clear();
    }

    pub fn set_rows(&mut self, rows: Vec<Row>) {
        // While searching, the folder's listing waits for the search to end.
        if let Some(search) = &mut self.search {
            search.saved = rows;
            self.loading = false;
            self.error = None;
            return;
        }
        let cursor_key = self.cursor.and_then(|i| self.view.get(i)).map(|&i| self.rows[i].key.clone());
        self.rows = rows;
        let keys: HashSet<&str> = self.rows.iter().map(|r| r.key.as_str()).collect();
        self.selected.retain(|k| keys.contains(k.as_str()));
        self.loading = false;
        self.error = None;
        self.rebuild_view();
        self.cursor = cursor_key.and_then(|k| self.view.iter().position(|&i| self.rows[i].key == k));
    }

    pub fn set_error(&mut self, error: String) {
        self.loading = false;
        self.error = Some(error);
        self.rows.clear();
        self.view.clear();
    }

    pub fn rows_mut(&mut self) -> &mut Vec<Row> {
        &mut self.rows
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// Start a search of the open folder and its subfolders for the filter text. Returns
    /// the request the hits must answer to and the text to look for.
    pub fn begin_search(&mut self) -> Option<(u64, String)> {
        let query = self.filter.trim().to_lowercase();
        if query.is_empty() || self.crumbs.is_empty() {
            return None;
        }
        self.search_req += 1;
        let saved = match self.search.take() {
            Some(old) => old.saved,
            None => std::mem::take(&mut self.rows),
        };
        self.rows.clear();
        self.selected.clear();
        self.cursor = None;
        self.anchor = None;
        self.scroll_offset = 0.0;
        self.search = Some(Search { req: self.search_req, query: query.clone(), done: false, folders: 0, saved });
        self.rebuild_view();
        Some((self.search_req, query))
    }

    /// Hits for search `req` (ignored when that search is over).
    pub fn add_hits(&mut self, req: u64, hits: Vec<Row>, folders: u64, done: bool) {
        let Some(search) = self.search.as_mut().filter(|s| s.req == req) else { return };
        search.folders = folders;
        search.done = done;
        let room = SEARCH_MAX_HITS.saturating_sub(self.rows.len());
        self.rows.extend(hits.into_iter().take(room));
        self.rebuild_view();
    }

    /// Set the filter text, as if typed (scripted tests).
    pub fn set_filter(&mut self, text: &str) {
        self.filter = text.to_string();
        self.filter_open = true;
        self.rebuild_view();
    }

    /// Back to the open folder's own rows.
    pub fn end_search(&mut self) {
        if let Some(search) = self.search.take() {
            self.rows = search.saved;
            self.selected.clear();
            self.cursor = None;
            self.rebuild_view();
        }
    }

    /// A thumbnail arrived (ignored unless it was asked for in this folder).
    pub fn set_thumb(&mut self, key: &str, texture: Option<egui::TextureHandle>) {
        if let Some(slot) = self.thumbs.get_mut(key) {
            *slot = texture;
        }
    }

    /// Start showing a folder size as being worked out.
    pub fn start_measure(&mut self, key: &str) {
        self.sizes.insert(key.to_string(), FolderSize::default());
    }

    /// Progress of a folder size; ignored unless it was asked for in this folder.
    pub fn set_size(&mut self, key: &str, size: FolderSize) {
        if let Some(s) = self.sizes.get_mut(key) {
            *s = size;
            if size.done && self.sort == SortBy::Size {
                self.rebuild_view();
            }
        }
    }

    /// Size of a row: a file's own, or a folder's once worked out.
    fn size_of(&self, row: &Row) -> u64 {
        if row.is_dir { self.sizes.get(&row.key).map(|s| s.bytes).unwrap_or(0) } else { row.size }
    }

    pub fn selected_rows(&self) -> Vec<Row> {
        self.view.iter().map(|&i| &self.rows[i]).filter(|r| self.selected.contains(&r.key)).cloned().collect()
    }

    pub fn rebuild_view(&mut self) {
        let needle = self.filter.trim().to_lowercase();
        let mut view: Vec<usize> = (0..self.rows.len())
            .filter(|&i| {
                let r = &self.rows[i];
                (self.show_hidden || !r.hidden) && (needle.is_empty() || matches_filter(&r.name.to_lowercase(), &needle))
            })
            .collect();
        let rows = &self.rows;
        let sizes = &self.sizes;
        let size = |r: &Row| if r.is_dir { sizes.get(&r.key).map(|s| s.bytes).unwrap_or(0) } else { r.size };
        let (sort, asc) = (self.sort, self.ascending);
        // Start pages ("This PC", the device's storages) keep their own order.
        let keep_order = self.crumbs.is_empty() && sort == SortBy::Name && asc;
        view.sort_by(|&a, &b| {
            if keep_order {
                return a.cmp(&b);
            }
            let (a, b) = (&rows[a], &rows[b]);
            b.is_dir.cmp(&a.is_dir).then_with(|| {
                let ord = match sort {
                    SortBy::Name => natural_cmp(&a.name, &b.name),
                    SortBy::Size => size(a).cmp(&size(b)).then_with(|| natural_cmp(&a.name, &b.name)),
                    SortBy::Modified => a.modified.cmp(&b.modified).then_with(|| natural_cmp(&a.name, &b.name)),
                };
                if asc { ord } else { ord.reverse() }
            })
        });
        // Hidden or filtered rows stay out of the selection, so nothing invisible gets copied.
        let visible: HashSet<&str> = view.iter().map(|&i| rows[i].key.as_str()).collect();
        self.selected.retain(|k| visible.contains(k.as_str()));
        self.view = view;
        if self.cursor.is_some_and(|c| c >= self.view.len()) {
            self.cursor = self.view.len().checked_sub(1);
        }
    }

    // -----------------------------------------------------------------------
    // Drawing

    pub fn ui(&mut self, ui: &mut Ui, env: &Env) -> Vec<Action> {
        let mut actions = Vec::new();
        let pal = Pal::of(ui.ctx());
        let outer = ui.available_rect_before_wrap();
        self.rect = outer;
        let incoming = self.incoming_drag(ui.ctx());
        let hover_target = self.hover_target(ui, env, incoming.is_some());

        let border = if hover_target.is_some() {
            Stroke::new(1.5, pal.accent)
        } else if env.active {
            Stroke::new(1.0, pal.border_strong)
        } else {
            Stroke::new(1.0, pal.border)
        };
        ui.painter().rect_filled(outer, 10.0, pal.pane);

        let header = Rect::from_min_size(outer.min, vec2(outer.width(), HEADER_H));
        let footer = Rect::from_min_max(pos2(outer.min.x, outer.max.y - FOOTER_H), outer.max);
        let body = Rect::from_min_max(pos2(outer.min.x, header.max.y), pos2(outer.max.x, footer.min.y));

        self.header_ui(ui, header, env, &mut actions);
        ui.painter().hline(outer.x_range(), header.max.y, Stroke::new(1.0, pal.border));
        ui.painter().hline(outer.x_range(), footer.min.y, Stroke::new(1.0, pal.border));

        self.zones.clear();
        if let Some(ph) = &env.placeholder {
            placeholder_ui(ui, body, ph);
        } else {
            let columns = Rect::from_min_size(body.min, vec2(body.width(), COLUMNS_H));
            let list = Rect::from_min_max(pos2(body.min.x, columns.max.y), body.max);
            self.columns_ui(ui, columns, &mut actions);
            ui.painter().hline(body.x_range(), columns.max.y, Stroke::new(1.0, pal.border));
            self.list_ui(ui, list, env, hover_target.as_ref(), &mut actions);
            self.zones.push((list, None));
        }
        self.footer_ui(ui, footer, env, &mut actions);
        ui.painter().rect_stroke(outer, 10.0, border, StrokeKind::Inside);

        // Finish an internal drag that ends over this pane.
        if let (Some(rows), Some(target)) = (incoming, hover_target)
            && ui.input(|i| i.pointer.any_released()) {
                let into = target.and_then(|k| self.rows.iter().find(|r| r.key == k).cloned());
                let moving = ui.input(|i| i.modifiers.shift);
                actions.push(Action::DropHere { rows, into, moving });
                egui::DragAndDrop::clear_payload(ui.ctx());
            }
        // Clicking anywhere in the pane makes it the active one.
        if ui.input(|i| i.pointer.any_pressed()) && ui.input(|i| i.pointer.interact_pos()).is_some_and(|p| outer.contains(p)) {
            actions.push(Action::Focus);
        }
        // The mouse's back and forward buttons.
        if ui.input(|i| i.pointer.hover_pos()).is_some_and(|p| outer.contains(p)) {
            if ui.input(|i| i.pointer.button_pressed(egui::PointerButton::Extra1)) {
                actions.push(Action::Back);
            } else if ui.input(|i| i.pointer.button_pressed(egui::PointerButton::Extra2)) {
                actions.push(Action::Forward);
            }
        }
        actions
    }

    /// Rows being dragged here from the other pane.
    fn incoming_drag(&self, ctx: &egui::Context) -> Option<Vec<Row>> {
        let payload = egui::DragAndDrop::payload::<DragRows>(ctx)?;
        (payload.from != self.side).then(|| payload.rows.clone())
    }

    /// Where a drag would land: `Some(None)` = the open folder, `Some(Some(key))` = a folder row.
    fn hover_target(&self, ui: &Ui, env: &Env, internal: bool) -> Option<Option<String>> {
        if let Some(t) = &env.external_hover {
            return Some(t.clone());
        }
        if !internal || env.placeholder.is_some() {
            return None;
        }
        let pos = ui.input(|i| i.pointer.hover_pos())?;
        if !self.rect.contains(pos) {
            return None;
        }
        for (rect, key) in &self.zones {
            if key.is_some() && rect.contains(pos) {
                return Some(key.clone());
            }
        }
        env.can_receive.then_some(None)
    }

    fn header_ui(&mut self, ui: &mut Ui, rect: Rect, env: &Env, actions: &mut Vec<Action>) {
        let pal = Pal::of(ui.ctx());
        let inner = rect.shrink2(vec2(10.0, 8.0));
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner).layout(egui::Layout::left_to_right(egui::Align::Center)));
        let ui = &mut child;
        ui.spacing_mut().item_spacing.x = 2.0;

        if icon_button(ui, icon::ARROW_LEFT, "Back (Alt+Left)", !self.back.is_empty()).clicked() {
            actions.push(Action::Back);
        }
        if icon_button(ui, icon::ARROW_RIGHT, "Forward (Alt+Right)", !self.forward.is_empty()).clicked() {
            actions.push(Action::Forward);
        }
        if icon_button(ui, icon::ARROW_UP, "Up one level (Backspace)", !self.crumbs.is_empty()).clicked() {
            actions.push(Action::Up);
        }
        ui.add_space(4.0);

        // Right-hand tools first, so the path gets whatever width is left.
        let tools_w = if self.filter_open { 280.0 } else { 124.0 };
        let path_w = (ui.available_width() - tools_w).max(60.0);
        let (path_rect, path_resp) = ui.allocate_exact_size(vec2(path_w, 28.0), Sense::click());
        if let Some(text) = &mut self.path_edit {
            let mut path_ui = ui.new_child(egui::UiBuilder::new().max_rect(path_rect).id_salt("path-edit"));
            let output = egui::TextEdit::singleline(text)
                .id_salt("path-edit")
                .desired_width(path_rect.width())
                .font(font(BODY))
                .margin(vec2(8.0, 5.0))
                .show(&mut path_ui);
            let edit = output.response;
            if self.focus_path {
                // Take the focus once, with the whole path selected so typing replaces it.
                self.focus_path = false;
                edit.request_focus();
                let all = egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(text.chars().count()));
                let mut state = output.state;
                state.cursor.set_char_range(Some(all));
                state.store(ui.ctx(), edit.id);
            }
            // A press anywhere outside the field leaves it, as does Escape or losing focus.
            let pressed_outside = ui.input(|i| {
                i.pointer.any_pressed() && i.pointer.press_origin().is_some_and(|p| !path_rect.contains(p))
            });
            if ui.input(|i| i.key_pressed(Key::Enter)) {
                actions.push(Action::TypedPath(text.clone()));
                self.path_edit = None;
            } else if pressed_outside || ui.input(|i| i.key_pressed(Key::Escape)) || edit.lost_focus() {
                self.path_edit = None;
                edit.surrender_focus();
            }
        } else {
            self.crumbs_ui(ui, path_rect, env, actions);
            if path_resp.double_clicked() || (path_resp.clicked() && ui.input(|i| i.modifiers.is_none())) {
                // Clicking the empty part of the path bar switches to typing a path.
                let clicked_on_crumb = ui.ctx().memory(|m| m.data.get_temp::<bool>(egui::Id::new(("crumb-hit", self.side as u8))).unwrap_or(false));
                if !clicked_on_crumb {
                    self.edit_path(env);
                }
            }
            if path_resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::Text);
            }
        }

        if self.filter_open {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.filter)
                    .hint_text("Filter, e.g. *.jpg")
                    .desired_width(150.0)
                    .margin(vec2(8.0, 5.0)),
            );
            if self.focus_filter {
                edit.request_focus();
                self.focus_filter = false;
            }
            let edit = edit.on_hover_text("Filters this folder. Press Enter to search the folders inside it too.");
            if edit.changed() {
                if self.search.is_some() {
                    self.end_search();
                    actions.push(Action::StopSearch);
                }
                self.rebuild_view();
            }
            if edit.lost_focus() && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter))
                && let Some((req, query)) = self.begin_search() {
                    actions.push(Action::Search { req, query });
                }
            if edit.has_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
                self.filter.clear();
                self.filter_open = false;
                if self.search.is_some() {
                    self.end_search();
                    actions.push(Action::StopSearch);
                }
                self.rebuild_view();
            }
        }
        let (view_glyph, view_tip) = if self.grid { (icon::LIST, "Show as a list") } else { (icon::SQUARES_FOUR, "Show thumbnails") };
        if icon_button(ui, view_glyph, view_tip, true).clicked() {
            actions.push(Action::SetGrid(!self.grid));
        }
        let pin = icon_button(ui, icon::PUSH_PIN, "Pinned folders", true);
        egui::Popup::menu(&pin).show(|ui| Self::pin_menu(ui, !self.crumbs.is_empty(), env, actions));
        let filter_icon = if self.filter_open { icon::X } else { icon::MAGNIFYING_GLASS };
        if icon_button(ui, filter_icon, if self.filter_open { "Clear filter" } else { "Filter (Ctrl+F)" }, true).clicked() {
            if self.filter_open {
                if self.search.is_some() {
                    self.end_search();
                    actions.push(Action::StopSearch);
                }
                self.filter.clear();
                self.filter_open = false;
                self.rebuild_view();
            } else {
                self.filter_open = true;
                self.focus_filter = true;
            }
        }
        let spin = self.loading && !self.rows.is_empty();
        if spin {
            let (r, _) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
            egui::Spinner::new().size(14.0).color(pal.muted).paint_at(ui, Rect::from_center_size(r.center(), vec2(14.0, 14.0)));
        } else if icon_button(ui, icon::ARROW_CLOCKWISE, "Refresh (F5)", true).clicked() {
            actions.push(Action::Refresh);
        }
    }

    fn pin_menu(ui: &mut Ui, in_folder: bool, env: &Env, actions: &mut Vec<Action>) {
        let pal = Pal::of(ui.ctx());
        ui.set_min_width(240.0);
        if env.pinned_here {
            if ui.button(format!("{}  Unpin this folder", icon::PUSH_PIN_SLASH)).clicked() {
                actions.push(Action::UnpinHere);
                ui.close();
            }
        } else if ui.add_enabled(in_folder, egui::Button::new(format!("{}  Pin this folder", icon::PUSH_PIN))).clicked() {
            actions.push(Action::PinHere);
            ui.close();
        }
        ui.separator();
        let mine: Vec<(usize, &PinView)> = env.pins.iter().enumerate().filter(|(_, p)| !p.suggested).collect();
        let suggested: Vec<(usize, &PinView)> = env.pins.iter().enumerate().filter(|(_, p)| p.suggested).collect();
        if mine.is_empty() {
            ui.label(egui::RichText::new("Pin folders you use often to get back to them in one click.").size(SMALL).color(pal.muted));
        }
        for (i, p) in mine {
            ui.horizontal(|ui| {
                let open = ui.add(egui::Button::new(format!("{}  {}", icon::FOLDER, p.label)).frame(false));
                if open.on_hover_text(&p.detail).clicked() {
                    actions.push(Action::OpenPin(i));
                    ui.close();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button(ui, icon::X, "Unpin", true).clicked() {
                        actions.push(Action::RemovePin(i));
                    }
                });
            });
        }
        if !suggested.is_empty() {
            ui.add_space(4.0);
            ui.label(egui::RichText::new("Suggested").size(SMALL).color(pal.text2));
            for (i, p) in suggested {
                let open = ui.add(egui::Button::new(format!("{}  {}", icon::FOLDER, p.label)).frame(false));
                if open.on_hover_text(&p.detail).clicked() {
                    actions.push(Action::OpenPin(i));
                    ui.close();
                }
            }
        }
    }

    /// Switch the path bar to typing a path.
    fn edit_path(&mut self, env: &Env) {
        self.path_edit = Some(self.path_text(env));
        self.focus_path = true;
    }

    fn path_text(&self, env: &Env) -> String {
        match self.side {
            Side::Local => self.crumbs.last().map(|c| c.key.clone()).unwrap_or_default(),
            Side::Device => {
                let names: Vec<&str> = self.crumbs.iter().map(|c| c.name.as_str()).collect();
                if names.is_empty() { env.root_name.to_string() } else { names.join("/") }
            }
        }
    }

    fn crumbs_ui(&mut self, ui: &mut Ui, rect: Rect, env: &Env, actions: &mut Vec<Action>) {
        let pal = Pal::of(ui.ctx());
        let sep = 18.0;
        let measure = |t: &str, f: egui::FontId| ui.painter().layout_no_wrap(t.to_owned(), f, pal.text).size().x;
        let mut items: Vec<(Option<usize>, String)> = vec![(None, env.root_name.to_string())];
        items.extend(self.crumbs.iter().enumerate().map(|(i, c)| (Some(i), c.name.clone())));
        let last = items.len() - 1;
        let width = |i: usize, s: &str| measure(s, if i == last { semibold(BODY) } else { font(BODY) }) + 10.0;

        // Drop crumbs after the root until the rest fits; "…" stands in for them.
        let mut first_shown = 1;
        let total = |from: usize| -> f32 {
            let mut w = 22.0 + width(0, &items[0].1);
            if from > 1 {
                w += sep + measure("…", font(BODY)) + 10.0;
            }
            for (i, it) in items.iter().enumerate().skip(from) {
                w += sep + width(i, &it.1);
            }
            w
        };
        while first_shown < last && total(first_shown) > rect.width() {
            first_shown += 1;
        }

        let hit_id = egui::Id::new(("crumb-hit", self.side as u8));
        let mut any_hit = false;
        let mut x = rect.min.x + 4.0;
        let y = rect.center().y;
        ui.painter().text(pos2(x + 8.0, y), Align2::CENTER_CENTER, env.title_icon, font(16.0), pal.text2);
        x += 22.0;
        let mut draw = |i: usize, label: &str, target: Option<Vec<Crumb>>, x: &mut f32| {
            let is_last = i == last;
            let f = if is_last { semibold(BODY) } else { font(BODY) };
            let w = (measure(label, f.clone()) + 10.0).min(rect.max.x - *x).max(0.0);
            let r = Rect::from_min_size(pos2(*x, rect.min.y + 2.0), vec2(w, rect.height() - 4.0));
            let resp = ui.interact(r, ui.id().with(("crumb", i)), Sense::click());
            if resp.hovered() && !is_last {
                ui.painter().rect_filled(r, 5.0, pal.hover);
                any_hit = true;
            }
            let color = if is_last { pal.text } else { pal.text2 };
            clipped_text(ui, r.shrink2(vec2(5.0, 0.0)), label, f, color, Align2::LEFT_CENTER);
            if resp.clicked() {
                any_hit = true;
                if let Some(t) = target
                    && !is_last {
                        actions.push(Action::Navigate(t));
                    }
            }
            *x += w;
        };
        draw(0, &items[0].1, Some(Vec::new()), &mut x);
        if first_shown > 1 {
            ui.painter().text(pos2(x + sep / 2.0, y), Align2::CENTER_CENTER, icon::CARET_RIGHT, font(11.0), pal.muted);
            x += sep;
            let target = self.crumbs[..first_shown - 1].to_vec();
            draw(first_shown - 1, "…", Some(target), &mut x);
        }
        for (i, item) in items.iter().enumerate().take(last + 1).skip(first_shown) {
            if x >= rect.max.x - 8.0 {
                break;
            }
            ui.painter().text(pos2(x + sep / 2.0, y), Align2::CENTER_CENTER, icon::CARET_RIGHT, font(11.0), pal.muted);
            x += sep;
            let target = self.crumbs[..i].to_vec();
            let label = item.1.clone();
            draw(i, &label, Some(target), &mut x);
        }
        ui.ctx().memory_mut(|m| m.data.insert_temp(hit_id, any_hit));
    }

    fn columns_ui(&mut self, ui: &mut Ui, rect: Rect, _actions: &mut Vec<Action>) {
        let pal = Pal::of(ui.ctx());
        let cols = Columns::new(rect);
        // Select-all checkbox.
        let n_sel = self.selected.len();
        let state = if n_sel == 0 { 0 } else if n_sel >= self.view.len() && !self.view.is_empty() { 1 } else { 2 };
        let cb_rect = Rect::from_center_size(pos2(rect.min.x + CHECK_X, rect.center().y), vec2(24.0, 24.0));
        let cb = ui.interact(cb_rect, ui.id().with("select-all"), Sense::click());
        paint_checkbox(ui, cb_rect.center(), state, cb.hovered());
        if cb.on_hover_text("Select all (Ctrl+A)").clicked() {
            if state == 1 {
                self.selected.clear();
            } else {
                self.selected = self.view.iter().map(|&i| self.rows[i].key.clone()).collect();
            }
        }

        let mut header = |r: Rect, label: &str, by: SortBy, right: bool| {
            let resp = ui.interact(r, ui.id().with(("col", label)), Sense::click());
            let active = self.sort == by;
            let color = if active || resp.hovered() { pal.text } else { pal.muted };
            let align = if right { Align2::RIGHT_CENTER } else { Align2::LEFT_CENTER };
            let text_rect = ui.painter().text(
                if right { pos2(r.max.x, r.center().y) } else { pos2(r.min.x, r.center().y) },
                align,
                label,
                font(SMALL),
                color,
            );
            if active {
                let glyph = if self.ascending { icon::CARET_UP } else { icon::CARET_DOWN };
                let x = if right { text_rect.min.x - 8.0 } else { text_rect.max.x + 8.0 };
                ui.painter().text(pos2(x, r.center().y), Align2::CENTER_CENTER, glyph, font(10.0), color);
            }
            if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                if self.sort == by {
                    self.ascending = !self.ascending;
                } else {
                    self.sort = by;
                    self.ascending = by == SortBy::Name;
                }
                self.rebuild_view();
            }
        };
        header(cols.name.with_min_x(rect.min.x + NAME_X), "Name", SortBy::Name, false);
        header(cols.size, "Size", SortBy::Size, true);
        if let Some(date) = cols.date {
            header(date, "Modified", SortBy::Modified, false);
        }
    }

    fn list_ui(&mut self, ui: &mut Ui, rect: Rect, env: &Env, hover: Option<&Option<String>>, actions: &mut Vec<Action>) {
        let pal = Pal::of(ui.ctx());
        let rect = match &self.search {
            Some(search) => {
                let band = Rect::from_min_size(rect.min, vec2(rect.width(), 32.0));
                ui.painter().rect_filled(band.shrink2(vec2(6.0, 3.0)), 6.0, pal.chip);
                let n = self.rows.len();
                let found = if n >= SEARCH_MAX_HITS { format!("the first {n} matches") } else if n == 1 { "1 match".into() } else { format!("{n} matches") };
                let text = if search.done {
                    format!("{}  {found} for '{}' here and in subfolders", icon::MAGNIFYING_GLASS, search.query)
                } else {
                    format!("{}  Searching subfolders… {} folders, {found}", icon::MAGNIFYING_GLASS, search.folders)
                };
                let text_rect = Rect::from_min_max(pos2(band.min.x + 16.0, band.min.y), pos2(band.max.x - 120.0, band.max.y));
                clipped_text(ui, text_rect, &text, font(SMALL), pal.text2, Align2::LEFT_CENTER);
                let b = Rect::from_min_max(pos2(band.max.x - 116.0, band.min.y + 5.0), pos2(band.max.x - 12.0, band.max.y - 5.0));
                let mut bui = ui.new_child(egui::UiBuilder::new().max_rect(b).layout(egui::Layout::right_to_left(egui::Align::Center)));
                let label = if search.done { "Back to folder" } else { "Stop" };
                if bui.small_button(label).clicked() {
                    if search.done {
                        self.end_search();
                    } else if let Some(s) = &mut self.search {
                        s.done = true;
                    }
                    actions.push(Action::StopSearch);
                }
                Rect::from_min_max(pos2(rect.min.x, band.max.y), rect.max)
            }
            None => rect,
        };
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(egui::Layout::top_down(egui::Align::Min)));
        child.set_clip_rect(rect.intersect(ui.clip_rect()));
        let ui = &mut child;

        if self.view.is_empty() {
            // Background still takes right-clicks and drops.
            let bg = ui.interact(rect, ui.id().with("empty-bg"), Sense::click());
            let (glyph, title, line) = if self.loading {
                let waiting = self.loading_since.elapsed().as_secs_f32() > 1.5 && self.side == Side::Device;
                (None, if waiting { "Waiting for the device…" } else { "Loading…" }.to_string(), String::new())
            } else if let Some(err) = &self.error {
                (Some(icon::WARNING), "Can't open this folder".to_string(), err.clone())
            } else if let Some(search) = &self.search {
                let title = if search.done { "Nothing found in this folder or its subfolders" } else { "Searching…" };
                (Some(icon::MAGNIFYING_GLASS), title.to_string(), String::new())
            } else if !self.rows.is_empty() {
                (Some(icon::MAGNIFYING_GLASS), "Nothing matches the filter".to_string(), String::new())
            } else {
                (Some(icon::FOLDER), "This folder is empty".to_string(), env.empty_hint.to_string())
            };
            let c = rect.center() - vec2(0.0, 30.0);
            match glyph {
                Some(g) => {
                    ui.painter().text(c, Align2::CENTER_CENTER, g, font(28.0), pal.muted);
                }
                None => egui::Spinner::new().size(22.0).color(pal.muted).paint_at(ui, Rect::from_center_size(c, vec2(22.0, 22.0))),
            }
            ui.painter().text(c + vec2(0.0, 30.0), Align2::CENTER_CENTER, title, semibold(BODY), pal.text2);
            if !line.is_empty() {
                let r = Rect::from_center_size(c + vec2(0.0, 52.0), vec2(rect.width() - 40.0, 20.0));
                clipped_text(ui, r, &line, font(SMALL), pal.muted, Align2::CENTER_CENTER);
            }
            if self.error.is_some() && !self.loading {
                let r = Rect::from_center_size(c + vec2(0.0, 84.0), vec2(90.0, 28.0));
                let mut b = ui.new_child(egui::UiBuilder::new().max_rect(r));
                if theme::secondary_button(&mut b, "Try again", true).clicked() {
                    actions.push(Action::Refresh);
                }
            }
            if hover == Some(&None) {
                ui.painter().rect_filled(rect.shrink(6.0), 8.0, pal.accent_bg.gamma_multiply(0.6));
            }
            bg.context_menu(|ui| Self::background_menu(ui, env, actions));
            return;
        }

        let cols = Columns::new(rect);
        let mut clicked: Option<(usize, bool)> = None; // (view index, on checkbox)
        let mut double: Option<usize> = None;
        let mut drag_from: Option<usize> = None;
        let mut menu_for: Option<usize> = None;
        let mut menu_resp: Option<egui::Response> = None;

        let total = self.view.len();
        // The grid lays tiles out in lines; the list has one row per line.
        let grid = self.grid;
        let per_line = if grid { ((rect.width() - 8.0) / TILE_W).floor().max(1.0) as usize } else { 1 };
        let line_h = if grid { TILE_H } else { ROW_H };
        let lines = total.div_ceil(per_line);
        self.grid_cols = per_line;
        let mut scroll = egui::ScrollArea::vertical().auto_shrink([false, false]).id_salt(("list", self.side as u8));
        if let Some(off) = self.scroll_to.take() {
            scroll = scroll.vertical_scroll_offset(off);
        }
        if self.scroll_to_cursor {
            if let Some(c) = self.cursor {
                let top = (c / per_line) as f32 * line_h;
                let mut off = self.scroll_offset;
                if top < off {
                    off = top;
                } else if top + line_h > off + self.view_height {
                    off = top + line_h - self.view_height;
                }
                scroll = scroll.vertical_scroll_offset(off.max(0.0));
            }
            self.scroll_to_cursor = false;
        }
        let selected = &self.selected;
        let rows = &self.rows;
        let view = &self.view;
        let cursor = self.cursor;
        let sizes = &self.sizes;
        let thumbs = &self.thumbs;
        let side = self.side;
        let mut zones = Vec::new();
        let mut want_thumbs: Vec<usize> = Vec::new();
        // Where the button went down, for telling a file drag from a selection box.
        let press = ui.input(|i| i.pointer.press_origin());
        let mut marquee_from: Option<Pos2> = None;
        // Presses on a grid line between or beside its tiles.
        let mut gap_marquee: Option<Pos2> = None;
        let mut gap_click = false;
        // show_rows places rows using the item spacing of the Ui it is given, so zero it here too.
        ui.spacing_mut().item_spacing.y = 0.0;
        let output = scroll.show_rows(ui, line_h, lines, |ui, range| {
            // What a row or tile does when clicked, dragged or right-clicked. `grab` says the
            // press was on the item's icon or name: dragging from there (or from anything
            // selected) moves files; dragging from elsewhere draws a selection box.
            let mut react = |vi: usize, r: Rect, resp: &egui::Response, over_cb: bool, grab: bool, row: &Row| {
                if row.is_dir {
                    zones.push((r, Some(row.key.clone())));
                }
                if resp.double_clicked() {
                    double = Some(vi);
                } else if resp.clicked() {
                    clicked = Some((vi, over_cb));
                }
                if resp.drag_started() {
                    if grab || selected.contains(&row.key) {
                        drag_from = Some(vi);
                    } else {
                        marquee_from = press;
                    }
                }
                if resp.secondary_clicked() {
                    menu_for = Some(vi);
                }
                if resp.context_menu_opened() || resp.secondary_clicked() {
                    menu_resp = Some(resp.clone());
                }
            };
            let size_text = |row: &Row| -> Option<String> {
                if row.is_dir {
                    sizes.get(&row.key).map(|s| match (s.done, s.partial) {
                        (false, _) => format!("{}…", droidhaul::human_size(s.bytes)),
                        (true, true) => format!("≥ {}", droidhaul::human_size(s.bytes)),
                        (true, false) => droidhaul::human_size(s.bytes),
                    })
                } else {
                    Some(droidhaul::human_size(row.size))
                }
            };
            for line in range {
                if grid {
                    // The line itself takes presses between and beside the tiles.
                    let (line_rect, line_resp) = ui.allocate_exact_size(vec2(ui.available_width(), TILE_H), Sense::click_and_drag());
                    if line_resp.drag_started() {
                        gap_marquee = press;
                    } else if line_resp.clicked() {
                        gap_click = true;
                    }
                    for col in 0..per_line {
                        let vi = line * per_line + col;
                        if vi >= total {
                            break;
                        }
                        let row = &rows[view[vi]];
                        let r = Rect::from_min_size(pos2(line_rect.min.x + 4.0 + col as f32 * TILE_W, line_rect.min.y), vec2(TILE_W, TILE_H));
                        let resp = ui.interact(r, ui.id().with(("tile", vi)), Sense::click_and_drag());
                        let card = r.shrink(4.0);
                        let is_sel = selected.contains(&row.key);
                        let drop_here = row.is_dir && hover == Some(&Some(row.key.clone()));
                        let bg = if drop_here || is_sel {
                            pal.accent_bg
                        } else if resp.hovered() {
                            pal.hover
                        } else {
                            Color32::TRANSPARENT
                        };
                        if bg != Color32::TRANSPARENT {
                            ui.painter().rect_filled(card, 8.0, bg);
                        }
                        if drop_here {
                            ui.painter().rect_stroke(card, 8.0, Stroke::new(1.5, pal.accent), StrokeKind::Inside);
                        } else if env.active && cursor == Some(vi) && !is_sel {
                            ui.painter().rect_stroke(card, 8.0, Stroke::new(1.0, pal.border_strong), StrokeKind::Inside);
                        }
                        let frame = Rect::from_min_size(card.min + vec2(6.0, 6.0), vec2(card.width() - 12.0, THUMB_H));
                        match thumbs.get(&row.key) {
                            Some(Some(tex)) => {
                                // Fit the picture in its frame, keeping its shape.
                                let size = tex.size_vec2();
                                let scale = (frame.width() / size.x).min(frame.height() / size.y);
                                let shown = Rect::from_center_size(frame.center(), size * scale);
                                ui.painter().image(tex.id(), shown, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                            }
                            found => {
                                if found.is_none() && !row.is_dir && wants_thumbnail(side, row) {
                                    want_thumbs.push(vi);
                                }
                                let color = if row.is_dir && row.icon == icon::FOLDER { pal.folder } else { pal.text2 };
                                ui.painter().text(frame.center(), Align2::CENTER_CENTER, row.icon, font(40.0), color);
                            }
                        }
                        let cb_center = pos2(card.min.x + 16.0, card.min.y + 16.0);
                        let cb_hit = Rect::from_center_size(cb_center, vec2(28.0, 28.0));
                        let over_cb = resp.hover_pos().is_some_and(|p| cb_hit.contains(p));
                        if is_sel || resp.hovered() || !selected.is_empty() {
                            paint_checkbox(ui, cb_center, is_sel as u8, over_cb);
                        }
                        let text_color = if is_sel { pal.accent_text } else if row.hidden { pal.muted } else { pal.text };
                        let name_rect = Rect::from_min_size(pos2(card.min.x + 4.0, frame.max.y + 4.0), vec2(card.width() - 8.0, 18.0));
                        clipped_text(ui, name_rect, &row.name, font(SMALL), text_color, Align2::CENTER_CENTER);
                        let detail = if !row.rel.is_empty() { Some(format!("in {}", row.location())) } else if !row.note.is_empty() { Some(row.note.clone()) } else { size_text(row) };
                        if let Some(detail) = detail {
                            let detail_rect = Rect::from_min_size(pos2(card.min.x + 4.0, name_rect.max.y), vec2(card.width() - 8.0, 16.0));
                            clipped_text(ui, detail_rect, &detail, font(11.0), pal.muted, Align2::CENTER_CENTER);
                        }
                        let resp = resp.on_hover_text(&row.name);
                        let grab = press.is_some_and(|p| !cb_hit.contains(p) && (frame.contains(p) || name_rect.expand(2.0).contains(p)));
                        react(vi, card, &resp, over_cb, grab, row);
                    }
                    continue;
                }
                let vi = line;
                let row = &rows[view[vi]];
                let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click_and_drag());
                let is_sel = selected.contains(&row.key);
                let drop_here = row.is_dir && hover == Some(&Some(row.key.clone()));
                let bg = if drop_here || is_sel {
                    pal.accent_bg
                } else if resp.hovered() {
                    pal.hover
                } else {
                    Color32::TRANSPARENT
                };
                let band = r.shrink2(vec2(6.0, 1.0));
                if bg != Color32::TRANSPARENT {
                    ui.painter().rect_filled(band, 6.0, bg);
                }
                if drop_here {
                    ui.painter().rect_stroke(band, 6.0, Stroke::new(1.5, pal.accent), StrokeKind::Inside);
                } else if env.active && cursor == Some(vi) && !is_sel {
                    ui.painter().rect_stroke(band, 6.0, Stroke::new(1.0, pal.border_strong), StrokeKind::Inside);
                }
                let y = r.center().y;
                let cb_hit = Rect::from_center_size(pos2(r.min.x + CHECK_X, y), vec2(28.0, ROW_H));
                let over_cb = resp.hover_pos().is_some_and(|p| cb_hit.contains(p));
                if is_sel || resp.hovered() || !selected.is_empty() {
                    paint_checkbox(ui, pos2(r.min.x + CHECK_X, y), is_sel as u8, over_cb);
                }
                let icon_color = if row.is_dir && row.icon == icon::FOLDER { pal.folder } else { pal.text2 };
                ui.painter().text(pos2(r.min.x + ICON_X, y), Align2::CENTER_CENTER, row.icon, font(17.0), icon_color);
                let text_color = if is_sel { pal.accent_text } else if row.hidden { pal.muted } else { pal.text };
                let name_rect = Rect::from_min_max(pos2(r.min.x + NAME_X, r.min.y), pos2(cols.name.max.x - 8.0, r.max.y));
                clipped_text(ui, name_rect, &row.name, font(BODY), text_color, Align2::LEFT_CENTER);
                if !row.rel.is_empty() {
                    // Where a search hit is, after its name.
                    let w = ui.painter().layout_no_wrap(row.name.clone(), font(BODY), text_color).size().x;
                    let at = Rect::from_min_max(pos2(name_rect.min.x + w + 10.0, name_rect.min.y), name_rect.max);
                    if at.width() > 30.0 {
                        clipped_text(ui, at, &format!("in {}", row.location()), font(SMALL), pal.muted, Align2::LEFT_CENTER);
                    }
                }
                if !row.note.is_empty() {
                    let note_rect = Rect::from_min_max(pos2(cols.size.min.x - 120.0, r.min.y), pos2(cols.date.map(|d| d.max.x).unwrap_or(cols.size.max.x), r.max.y));
                    clipped_text(ui, note_rect, &row.note, font(SMALL), pal.muted, Align2::RIGHT_CENTER);
                } else {
                    if let Some(text) = size_text(row) {
                        let size_rect = Rect::from_min_max(pos2(cols.size.min.x, r.min.y), pos2(cols.size.max.x, r.max.y));
                        clipped_text(ui, size_rect, &text, font(SMALL), pal.muted, Align2::RIGHT_CENTER);
                    }
                    if let Some(date) = cols.date {
                        let date_rect = Rect::from_min_max(pos2(date.min.x, r.min.y), pos2(date.max.x, r.max.y));
                        let text = droidhaul::transfer::modified_string(row.modified);
                        clipped_text(ui, date_rect, &text, font(SMALL), pal.muted, Align2::LEFT_CENTER);
                    }
                }
                let grab = resp.drag_started()
                    && press.is_some_and(|p| {
                        let name_w = ui.painter().layout_no_wrap(row.name.clone(), font(BODY), text_color).size().x;
                        let name_end = (name_rect.min.x + name_w).min(name_rect.max.x) + 8.0;
                        p.x >= r.min.x + ICON_X - 12.0 && p.x <= name_end
                    });
                react(vi, r, &resp, over_cb, grab, row);
            }
        });
        marquee_from = marquee_from.or(gap_marquee);
        if gap_click && clicked.is_none() {
            clicked = Some((usize::MAX, false));
        }
        // Space below the last row: clicks clear the selection, right-click offers folder actions.
        // show_rows only gives its closure room for the visible rows, so this lives outside it.
        let view_rect = output.inner_rect;
        let rows_bottom = view_rect.min.y - output.state.offset.y + lines as f32 * line_h;
        let rest = Rect::from_min_max(pos2(view_rect.min.x, rows_bottom.max(view_rect.min.y)), view_rect.max);
        if rest.height() > 2.0 {
            let bg = ui.interact(rest, ui.id().with("list-bg"), Sense::click_and_drag());
            if bg.drag_started() {
                marquee_from = press;
            } else if bg.clicked() {
                clicked = Some((usize::MAX, false));
            }
            bg.context_menu(|ui| Self::background_menu(ui, env, actions));
        }
        let modifiers = ui.input(|i| i.modifiers);
        self.marquee_ui(ui, &output, line_h, lines, per_line, marquee_from, modifiers);
        self.zones = zones;
        self.scroll_offset = output.state.offset.y;
        self.view_height = output.inner_rect.height();
        if !want_thumbs.is_empty() {
            let wanted: Vec<Row> = want_thumbs.into_iter().map(|vi| self.rows[self.view[vi]].clone()).collect();
            for r in &wanted {
                self.thumbs.insert(r.key.clone(), None);
            }
            actions.push(Action::WantThumbs(wanted));
        }

        if hover == Some(&None) {
            ui.painter().rect_stroke(rect.shrink(3.0), 8.0, Stroke::new(1.5, pal.accent.gamma_multiply(0.5)), StrokeKind::Inside);
        }

        if let Some(vi) = double {
            let row = self.rows[self.view[vi]].clone();
            if row.is_dir {
                let mut crumbs = self.crumbs.clone();
                crumbs.extend(row.rel.iter().cloned());
                crumbs.push(Crumb { key: row.key.clone(), name: row.name.clone() });
                actions.push(Action::Navigate(crumbs));
            } else {
                actions.push(Action::Open(row));
            }
        } else if let Some((vi, on_checkbox)) = clicked {
            if vi == usize::MAX {
                if modifiers.is_none() {
                    self.selected.clear();
                }
            } else {
                self.click(vi, if on_checkbox { Modifiers::COMMAND } else { modifiers });
            }
        }
        if let Some(vi) = menu_for {
            let key = &self.rows[self.view[vi]].key;
            if !self.selected.contains(key) {
                self.click(vi, Modifiers::NONE);
            }
        }
        if let Some(resp) = menu_resp {
            resp.context_menu(|ui| self.row_menu(ui, env, actions));
        }
        if let Some(vi) = drag_from {
            let key = self.rows[self.view[vi]].key.clone();
            if !self.selected.contains(&key) {
                self.click(vi, Modifiers::NONE);
            }
            let rows = self.selected_rows();
            if !rows.is_empty() {
                egui::DragAndDrop::set_payload(ui.ctx(), DragRows { from: self.side, rows });
            }
        }
    }

    fn row_menu(&mut self, ui: &mut Ui, env: &Env, actions: &mut Vec<Action>) {
        let rows = self.selected_rows();
        let n = rows.len();
        if n == 1 {
            let label = if rows[0].is_dir { "Open" } else { "Open file" };
            if ui.button(format!("{}  {label}", icon::ARROW_SQUARE_OUT)).clicked() {
                let row = rows[0].clone();
                if row.is_dir {
                    let mut crumbs = self.crumbs.clone();
                    crumbs.extend(row.rel.iter().cloned());
                    crumbs.push(Crumb { key: row.key.clone(), name: row.name.clone() });
                    actions.push(Action::Navigate(crumbs));
                } else {
                    actions.push(Action::Open(row));
                }
                ui.close();
            }
        }
        let arrow = if env.copy_to_right { icon::ARROW_RIGHT } else { icon::ARROW_LEFT };
        if ui.add_enabled(env.other_can_receive, egui::Button::new(format!("{arrow}  {}", env.copy_label))).clicked() {
            actions.push(Action::Copy(rows.clone()));
            ui.close();
        }
        if ui.add_enabled(env.other_can_receive, egui::Button::new(format!("{}  {}", icon::ARROWS_LEFT_RIGHT, env.move_label))).clicked() {
            actions.push(Action::Move(rows.clone()));
            ui.close();
        }
        ui.separator();
        if ui.add_enabled(env.can_modify, egui::Button::new(format!("{}  Cut", icon::SCISSORS)).shortcut_text("Ctrl+X")).clicked() {
            actions.push(Action::ClipCut(rows.clone()));
            ui.close();
        }
        if ui.add(egui::Button::new(format!("{}  Copy", icon::COPY)).shortcut_text("Ctrl+C")).clicked() {
            actions.push(Action::ClipCopy(rows.clone()));
            ui.close();
        }
        if env.paste {
            let can = env.can_receive && crate::paste::has_files();
            let folder = rows.iter().find(|r| n == 1 && r.is_dir).cloned();
            let label = if folder.is_some() { "Paste into folder" } else { "Paste" };
            if ui.add_enabled(can, egui::Button::new(format!("{}  {label}", icon::CLIPBOARD))).clicked() {
                actions.push(Action::Paste(folder));
                ui.close();
            }
        }
        ui.separator();
        if ui.add_enabled(n == 1 && env.can_modify, egui::Button::new(format!("{}  Rename", icon::PENCIL))).clicked() {
            actions.push(Action::Rename(rows[0].clone()));
            ui.close();
        }
        if ui.add_enabled(env.can_modify, egui::Button::new(format!("{}  Delete", icon::TRASH))).clicked() {
            actions.push(Action::Delete(rows.clone()));
            ui.close();
        }
        if self.side == Side::Local && n == 1
            && ui.button(format!("{}  Show in Explorer", icon::FOLDER)).clicked() {
                actions.push(Action::Reveal(rows[0].clone()));
                ui.close();
            }
        ui.separator();
        if rows.iter().any(|r| r.is_dir) && ui.button(format!("{}  Calculate size", icon::CHART_PIE)).clicked() {
            actions.push(Action::MeasureSize(rows.clone()));
            ui.close();
        }
        if n == 1 && rows[0].is_dir && !self.crumbs.is_empty() && ui.button(format!("{}  Pin folder", icon::PUSH_PIN)).clicked() {
            actions.push(Action::PinRow(rows[0].clone()));
            ui.close();
        }
        if ui.add_enabled(env.can_modify, egui::Button::new(format!("{}  New folder", icon::FOLDER_PLUS))).clicked() {
            actions.push(Action::NewFolder);
            ui.close();
        }
    }

    fn background_menu(ui: &mut Ui, env: &Env, actions: &mut Vec<Action>) {
        if env.paste {
            let can = env.can_receive && crate::paste::has_files();
            if ui.add_enabled(can, egui::Button::new(format!("{}  Paste", icon::CLIPBOARD))).clicked() {
                actions.push(Action::Paste(None));
                ui.close();
            }
            ui.separator();
        }
        if ui.add_enabled(env.can_modify, egui::Button::new(format!("{}  New folder", icon::FOLDER_PLUS))).clicked() {
            actions.push(Action::NewFolder);
            ui.close();
        }
        if ui.button(format!("{}  Refresh", icon::ARROW_CLOCKWISE)).clicked() {
            actions.push(Action::Refresh);
            ui.close();
        }
    }

    fn footer_ui(&mut self, ui: &mut Ui, rect: Rect, env: &Env, actions: &mut Vec<Action>) {
        let pal = Pal::of(ui.ctx());
        let inner = rect.shrink2(vec2(12.0, 10.0));
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner).layout(egui::Layout::left_to_right(egui::Align::Center)));
        let ui = &mut child;
        let sel = self.selected_rows();
        let summary = if env.placeholder.is_some() {
            String::new()
        } else if sel.is_empty() {
            let n = self.view.len();
            let mut s = if n == 1 { "1 item".to_string() } else { format!("{n} items") };
            if !self.filter.trim().is_empty() {
                s += " (filtered)";
            }
            if let Some((_, free)) = env.free {
                s += &format!(" · {} free", droidhaul::human_size(free));
            }
            s
        } else {
            let files: u64 = sel.iter().map(|r| self.size_of(r)).sum();
            let folders = sel.iter().filter(|r| r.is_dir).count();
            let mut s = format!("{} selected", sel.len());
            if files > 0 {
                s += &format!(" · {}", droidhaul::human_size(files));
            }
            if folders > 0 && folders < sel.len() {
                s += &format!(" · {folders} folder{}", if folders == 1 { "" } else { "s" });
            }
            s
        };
        ui.label(egui::RichText::new(summary).color(pal.text2).size(SMALL));

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let can_copy = !sel.is_empty() && env.other_can_receive;
            let arrow = if env.copy_to_right { icon::ARROW_RIGHT } else { icon::ARROW_LEFT };
            let label = if env.copy_to_right { format!("{}  {arrow}", env.copy_label) } else { format!("{arrow}  {}", env.copy_label) };
            let resp = theme::primary_button(ui, &label, can_copy);
            let tip = if sel.is_empty() {
                "Select files first (click the checkboxes)".to_string()
            } else if !env.other_can_receive {
                "Open a folder on the other side first".to_string()
            } else {
                format!("{} (Ctrl+Enter)", env.copy_label)
            };
            if resp.on_hover_text(tip).clicked() && can_copy {
                actions.push(Action::Copy(sel.clone()));
            }
            ui.add_space(6.0);
            let one = sel.len() == 1;
            if icon_button(ui, icon::TRASH, "Delete (Del)", env.can_modify && !sel.is_empty()).clicked() {
                actions.push(Action::Delete(sel.clone()));
            }
            if icon_button(ui, icon::PENCIL, "Rename (F2)", env.can_modify && one).clicked() {
                actions.push(Action::Rename(sel[0].clone()));
            }
            if icon_button(ui, icon::FOLDER_PLUS, "New folder (Ctrl+Shift+N)", env.can_modify).clicked() {
                actions.push(Action::NewFolder);
            }
        });
    }

    // -----------------------------------------------------------------------
    // Mouse and keyboard selection

    fn click(&mut self, vi: usize, m: Modifiers) {
        let key = self.rows[self.view[vi]].key.clone();
        if m.shift {
            let anchor = self.anchor.unwrap_or(vi);
            if !m.command {
                self.selected.clear();
            }
            for i in anchor.min(vi)..=anchor.max(vi) {
                self.selected.insert(self.rows[self.view[i]].key.clone());
            }
        } else if m.command {
            if !self.selected.remove(&key) {
                self.selected.insert(key);
            }
            self.anchor = Some(vi);
        } else {
            self.selected.clear();
            self.selected.insert(key);
            self.anchor = Some(vi);
        }
        self.cursor = Some(vi);
    }

    /// Start, follow and draw a selection box. Everything it touches is selected, on top
    /// of the earlier selection when Ctrl or Shift was held as it began.
    #[allow(clippy::too_many_arguments)]
    fn marquee_ui(
        &mut self,
        ui: &Ui,
        output: &egui::scroll_area::ScrollAreaOutput<()>,
        line_h: f32,
        lines: usize,
        per_line: usize,
        begin: Option<Pos2>,
        modifiers: Modifiers,
    ) {
        let view = output.inner_rect;
        let offset = output.state.offset.y;
        let to_content = |p: Pos2| pos2(p.x, p.y - view.min.y + offset);
        if let Some(p) = begin {
            let base = if modifiers.command || modifiers.shift { self.selected.clone() } else { HashSet::new() };
            self.marquee = Some(Marquee { start: to_content(p), base });
        }
        let Some(m) = &self.marquee else { return };
        let (down, pos, dt) = ui.input(|i| (i.pointer.primary_down(), i.pointer.latest_pos(), i.stable_dt));
        let Some(pos) = pos.filter(|_| down) else {
            self.marquee = None;
            return;
        };
        let area = Rect::from_two_pos(m.start, to_content(pos));
        let mut selected = m.base.clone();
        let mut last_hit = None;
        if lines > 0 {
            let first = (area.min.y / line_h).floor().max(0.0) as usize;
            let last = ((area.max.y / line_h).floor().max(0.0) as usize).min(lines - 1);
            for line in first..=last {
                for col in 0..per_line {
                    let vi = line * per_line + col;
                    if vi >= self.view.len() {
                        break;
                    }
                    let top = line as f32 * line_h;
                    let item = if self.grid {
                        Rect::from_min_size(pos2(view.min.x + 4.0 + col as f32 * TILE_W, top), vec2(TILE_W, TILE_H)).shrink(4.0)
                    } else {
                        Rect::from_min_max(pos2(view.min.x + 6.0, top), pos2(view.max.x - 6.0, top + line_h))
                    };
                    if item.intersects(area) {
                        selected.insert(self.rows[self.view[vi]].key.clone());
                        last_hit = Some(vi);
                    }
                }
            }
        }
        self.selected = selected;
        if last_hit.is_some() {
            self.cursor = last_hit;
        }

        // Scroll when the pointer goes past the top or bottom edge.
        let edge = 20.0;
        let past = if pos.y < view.min.y + edge {
            pos.y - (view.min.y + edge)
        } else if pos.y > view.max.y - edge {
            pos.y - (view.max.y - edge)
        } else {
            0.0
        };
        if past != 0.0 {
            let max = (lines as f32 * line_h - view.height()).max(0.0);
            let next = (offset + past * 14.0 * dt.min(0.1)).clamp(0.0, max);
            if next != offset {
                self.scroll_to = Some(next);
            }
        }
        ui.ctx().request_repaint();

        let pal = Pal::of(ui.ctx());
        let start = pos2(m.start.x, m.start.y - offset + view.min.y);
        let shown = Rect::from_two_pos(start, pos).intersect(view);
        if shown.width() > 0.0 && shown.height() > 0.0 {
            let painter = ui.painter().with_clip_rect(view);
            painter.rect_filled(shown, 2.0, pal.accent.gamma_multiply(0.12));
            painter.rect_stroke(shown, 2.0, Stroke::new(1.0, pal.accent.gamma_multiply(0.8)), StrokeKind::Inside);
        }
    }

    /// Keyboard handling for the active pane, when no text field has focus.
    pub fn keyboard(&mut self, ctx: &egui::Context, env: &Env, actions: &mut Vec<Action>) {
        if env.placeholder.is_some() || self.path_edit.is_some() {
            return;
        }
        let (m, keys, copy, cut) = ctx.input(|i| {
            let keys: Vec<Key> = [
                Key::ArrowDown,
                Key::ArrowUp,
                Key::Home,
                Key::End,
                Key::PageDown,
                Key::PageUp,
                Key::Enter,
                Key::Space,
                Key::Backspace,
                Key::Delete,
                Key::F2,
                Key::F5,
                Key::Escape,
                Key::A,
                Key::F,
                Key::N,
                Key::L,
                Key::C,
                Key::X,
                Key::ArrowLeft,
                Key::ArrowRight,
            ]
            .into_iter()
            .filter(|k| i.key_pressed(*k))
            .collect();
            // The window turns Ctrl+C into a copy event rather than a key press.
            let copy = i.events.iter().any(|e| matches!(e, egui::Event::Copy));
            let cut = i.events.iter().any(|e| matches!(e, egui::Event::Cut));
            (i.modifiers, keys, copy, cut)
        });
        let rows = self.selected_rows();
        if !rows.is_empty() {
            if copy {
                actions.push(Action::ClipCopy(rows.clone()));
            }
            if cut && env.can_modify {
                actions.push(Action::ClipCut(rows));
            }
        }
        let n = self.view.len();
        // In the grid, up and down move a whole line of tiles; left and right one tile.
        let step = if self.grid { self.grid_cols.max(1) } else { 1 };
        let line_h = if self.grid { TILE_H } else { ROW_H };
        let page = ((self.view_height / line_h) as usize).max(1) * step;
        for key in keys {
            let mut moved = None;
            match key {
                Key::ArrowDown if n > 0 => moved = Some(self.cursor.map(|c| (c + step).min(n - 1)).unwrap_or(0)),
                Key::ArrowUp if n > 0 && !m.alt => moved = Some(self.cursor.map(|c| c.saturating_sub(step)).unwrap_or(0)),
                Key::ArrowRight if n > 0 && self.grid && !m.alt => moved = Some(self.cursor.map(|c| (c + 1).min(n - 1)).unwrap_or(0)),
                Key::ArrowLeft if n > 0 && self.grid && !m.alt => moved = Some(self.cursor.map(|c| c.saturating_sub(1)).unwrap_or(0)),
                Key::Home if n > 0 => moved = Some(0),
                Key::End if n > 0 => moved = Some(n - 1),
                Key::PageDown if n > 0 => moved = Some(self.cursor.map(|c| (c + page).min(n - 1)).unwrap_or(0)),
                Key::PageUp if n > 0 => moved = Some(self.cursor.map(|c| c.saturating_sub(page)).unwrap_or(0)),
                Key::Space => {
                    if let Some(c) = self.cursor {
                        let key = self.rows[self.view[c]].key.clone();
                        if !self.selected.remove(&key) {
                            self.selected.insert(key);
                        }
                        self.anchor = Some(c);
                    }
                }
                Key::Enter if m.command => {
                    let rows = self.selected_rows();
                    if !rows.is_empty() && env.other_can_receive {
                        actions.push(Action::Copy(rows));
                    }
                }
                Key::Enter => {
                    if let Some(c) = self.cursor {
                        let row = self.rows[self.view[c]].clone();
                        if row.is_dir {
                            let mut crumbs = self.crumbs.clone();
                            crumbs.extend(row.rel.iter().cloned());
                            crumbs.push(Crumb { key: row.key.clone(), name: row.name.clone() });
                            actions.push(Action::Navigate(crumbs));
                        } else {
                            actions.push(Action::Open(row));
                        }
                    }
                }
                Key::Backspace => actions.push(Action::Up),
                Key::ArrowLeft if m.alt => actions.push(Action::Back),
                Key::ArrowRight if m.alt => actions.push(Action::Forward),
                Key::ArrowUp if m.alt => actions.push(Action::Up),
                Key::Delete => {
                    let rows = self.selected_rows();
                    if !rows.is_empty() && env.can_modify {
                        actions.push(Action::Delete(rows));
                    }
                }
                Key::F2 => {
                    let rows = self.selected_rows();
                    if rows.len() == 1 && env.can_modify {
                        actions.push(Action::Rename(rows[0].clone()));
                    }
                }
                Key::F5 => actions.push(Action::Refresh),
                Key::Escape => self.selected.clear(),
                Key::A if m.command => self.selected = self.view.iter().map(|&i| self.rows[i].key.clone()).collect(),
                Key::F if m.command => {
                    self.filter_open = true;
                    self.focus_filter = true;
                }
                Key::N if m.command && m.shift && env.can_modify => actions.push(Action::NewFolder),
                Key::L if m.command => self.edit_path(env),
                Key::C if m.command && !copy => {
                    let rows = self.selected_rows();
                    if !rows.is_empty() {
                        actions.push(Action::ClipCopy(rows));
                    }
                }
                Key::X if m.command && !cut && env.can_modify => {
                    let rows = self.selected_rows();
                    if !rows.is_empty() {
                        actions.push(Action::ClipCut(rows));
                    }
                }
                _ => {}
            }
            if m.alt {
                continue;
            }
            if let Some(to) = moved {
                if m.shift {
                    let anchor = self.anchor.unwrap_or(self.cursor.unwrap_or(to));
                    self.anchor = Some(anchor);
                    self.selected.clear();
                    for i in anchor.min(to)..=anchor.max(to) {
                        self.selected.insert(self.rows[self.view[i]].key.clone());
                    }
                } else if !m.command {
                    self.selected.clear();
                    self.selected.insert(self.rows[self.view[to]].key.clone());
                    self.anchor = Some(to);
                }
                self.cursor = Some(to);
                self.scroll_to_cursor = true;
            }
        }
    }
}

/// Column layout for a list of the given width.
struct Columns {
    name: Rect,
    size: Rect,
    date: Option<Rect>,
}

impl Columns {
    fn new(r: Rect) -> Columns {
        let show_date = r.width() > 430.0;
        let date_w = if show_date { 130.0 } else { 0.0 };
        let size_w = 76.0;
        let right = r.max.x - 14.0;
        let date = show_date.then(|| Rect::from_min_max(pos2(right - date_w, r.min.y), pos2(right, r.max.y)));
        let size_max = if show_date { right - date_w - 16.0 } else { right };
        let size = Rect::from_min_max(pos2(size_max - size_w, r.min.y), pos2(size_max, r.max.y));
        let name = Rect::from_min_max(r.min, pos2(size.min.x, r.max.y));
        Columns { name, size, date }
    }
}

fn placeholder_ui(ui: &mut Ui, rect: Rect, ph: &Placeholder) {
    let pal = Pal::of(ui.ctx());
    let width = (rect.width() - 48.0).min(360.0);
    let mut y = rect.center().y - 30.0 - ph.lines.len() as f32 * 10.0;
    let cx = rect.center().x;
    if ph.busy {
        egui::Spinner::new().size(26.0).color(pal.muted).paint_at(ui, Rect::from_center_size(pos2(cx, y), vec2(26.0, 26.0)));
    } else {
        ui.painter().text(pos2(cx, y), Align2::CENTER_CENTER, ph.icon, font(34.0), pal.muted);
    }
    y += 36.0;
    ui.painter().text(pos2(cx, y), Align2::CENTER_CENTER, &ph.title, semibold(15.0), pal.text);
    y += 26.0;
    for line in &ph.lines {
        let galley = ui.painter().layout(line.clone(), font(BODY), pal.text2, width);
        let pos = Pos2::new(cx - galley.size().x / 2.0, y);
        let h = galley.size().y;
        ui.painter().galley(pos, galley, pal.text2);
        y += h + 6.0;
    }
}

/// Files worth a thumbnail: photos and videos (on the PC the Shell makes them for both).
fn wants_thumbnail(_side: Side, row: &Row) -> bool {
    droidhaul::thumbs::is_image(&row.name) || droidhaul::thumbs::is_video(&row.name)
}

/// Case-insensitive substring match, or a glob when the filter contains `*` or `?`.
pub fn matches_filter(name: &str, filter: &str) -> bool {
    if !filter.contains(['*', '?']) {
        return name.contains(filter);
    }
    fn glob(p: &[char], s: &[char]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (Some('*'), _) => glob(&p[1..], s) || (!s.is_empty() && glob(p, &s[1..])),
            (Some('?'), Some(_)) => glob(&p[1..], &s[1..]),
            (Some(a), Some(b)) if a == b => glob(&p[1..], &s[1..]),
            _ => false,
        }
    }
    let p: Vec<char> = filter.chars().collect();
    let s: Vec<char> = name.chars().collect();
    filter.split_whitespace().count() > 0 && glob(&p, &s)
}

/// Name order that puts `img2` before `img10`.
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(&b),
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(c) = x.peek().copied().filter(char::is_ascii_digit) {
                    na.push(c);
                    x.next();
                }
                let mut nb = String::new();
                while let Some(d) = y.peek().copied().filter(char::is_ascii_digit) {
                    nb.push(d);
                    y.next();
                }
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (Some(c), Some(d)) => {
                if c != d {
                    return c.cmp(&d);
                }
                x.next();
                y.next();
            }
        }
    }
}
