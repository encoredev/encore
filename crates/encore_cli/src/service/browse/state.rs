//! The picker's state, and what each key does to it. Kept apart from the
//! terminal ([`super::view`] draws it, [`super::run`] drives it) so it can be
//! tested without one.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use encore_platform::service_templates::ServiceTemplate;

use super::preview::{Preview, suggested_name};
use crate::service::catalog::{self, Category};

/// The languages templates are written in, in the order the menu lists them.
pub const LANGS: [&str; 4] = ["go", "typescript", "python", "rust"];

/// A tab of the picker: the results of a search, or a category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tab {
    Matches,
    Category(Category),
}

/// Something being fetched in the background.
#[derive(Debug)]
pub enum Loading<T> {
    Pending,
    Ready(T),
    Failed(String),
}

/// A description sent to the platform to be matched against the templates.
#[derive(Debug)]
pub struct Search {
    pub query: String,
    /// The language it was searched in, which the matches are in.
    pub lang: Option<String>,
    /// The matching templates' ids, best first.
    pub results: Loading<Vec<String>>,
}

/// What the picker is showing, and so what the keys do.
pub enum Mode {
    /// The list, with the highlighted template's preview.
    Browse,
    /// Typing into the search line.
    Typing,
    /// The language menu, with the highlighted entry (0 is "any").
    Language { cursor: usize },
    /// The highlighted template's preview on a screen of its own, for a
    /// terminal too narrow to show it beside the list.
    Details,
    /// Reading the highlighted template's files.
    Files(FilesView),
    /// Naming the service the highlighted template is to become.
    Name(NameForm),
    /// The keys, listed.
    Help,
}

/// Where the file reader is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilesView {
    /// The file shown, as an index into [`Preview::files`].
    pub file: usize,
    /// The first line shown, 0-based.
    pub scroll: usize,
    /// The note last jumped to with `n`, by its 0-based line.
    pub note: Option<usize>,
    /// Whether ← goes back to the details screen rather than the list.
    pub from_details: bool,
}

/// Which field of the name form is being typed into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Name,
    Dir,
}

/// The service's name and directory, as the user is filling them in.
pub struct NameForm {
    pub id: String,
    pub name: String,
    /// Relative to the current directory.
    pub dir: String,
    /// Once the directory is typed into, it no longer follows the name.
    dir_edited: bool,
    pub field: Field,
    back: Back,
}

/// Where leaving the name form goes back to.
#[derive(Debug, Clone, Copy)]
enum Back {
    Browse,
    Details,
    Files(FilesView),
}

/// What the loop running the picker has to do after a key.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Leave without choosing.
    Quit,
    /// Match `query` against the templates on the platform.
    Search { query: String, lang: Option<String> },
    /// Create the service.
    Pick(Picked),
}

/// The template chosen, and the service it is to become.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picked {
    pub id: String,
    pub name: String,
    /// Where to write it, as typed, joined to the current directory.
    pub dir: PathBuf,
}

/// What the picker is adding a service to.
pub struct Context {
    pub app_root: PathBuf,
    pub cwd: PathBuf,
    /// The app's services, which the new one's name must not be.
    pub existing: BTreeSet<String>,
    /// The name and directory given on the command line, if any.
    pub name: Option<String>,
    pub dir: Option<PathBuf>,
}

pub struct State {
    /// Every template, in category order, then by title and language.
    templates: Vec<ServiceTemplate>,
    /// The only filter: the language templates are shown in.
    pub lang: Option<String>,
    /// The search line's text.
    pub query: String,
    /// The last description sent to the platform, while it stands.
    pub search: Option<Search>,
    pub tab: Tab,
    /// The highlighted row of each tab, kept when switching between them.
    selected: HashMap<Tab, usize>,
    pub mode: Mode,
    /// The templates looked at so far, by id.
    pub previews: HashMap<String, Loading<Preview>>,
    /// The app's secrets that have a value: each one's name, and its service
    /// for a service's own.
    pub secrets: Vec<(String, Option<String>)>,
    /// Whether the terminal is too small to show the preview beside the list;
    /// set by the view as it draws.
    pub compact: bool,
    /// How many lines of a file the reader shows; set by the view.
    pub viewport: usize,
    ctx: Context,
}

impl State {
    /// A picker over `templates`. `lang` and `category` preset the filter and
    /// the tab. With `describe`, it opens on that description's matches: the
    /// search to run is returned with it.
    pub fn new(
        templates: &[ServiceTemplate],
        ctx: Context,
        lang: Option<String>,
        category: Option<Category>,
        describe: Option<String>,
    ) -> (State, Option<Action>) {
        let templates: Vec<ServiceTemplate> = catalog::sections(templates)
            .into_iter()
            .flat_map(|s| s.templates)
            .collect();
        let mut state = State {
            tab: Tab::Category(category.unwrap_or(Category::Integration)),
            templates,
            lang,
            query: String::new(),
            search: None,
            selected: HashMap::new(),
            mode: Mode::Browse,
            previews: HashMap::new(),
            secrets: Vec::new(),
            compact: false,
            viewport: 20,
            ctx,
        };
        // Without a category asked for, open on the first with any templates.
        if category.is_none()
            && let Some(&c) = Category::ALL
                .iter()
                .find(|&&c| !state.visible(Tab::Category(c)).is_empty())
        {
            state.tab = Tab::Category(c);
        }
        let action = describe.and_then(|d| {
            state.query = d;
            state.submit()
        });
        (state, action)
    }

    /// How many templates there are in all.
    pub fn total(&self) -> usize {
        self.templates.len()
    }

    /// The tabs, in order: the search's matches while there is a search, then
    /// every category.
    pub fn tabs(&self) -> Vec<Tab> {
        let mut tabs = Vec::with_capacity(4);
        if self.search.is_some() {
            tabs.push(Tab::Matches);
        }
        tabs.extend(Category::ALL.map(Tab::Category));
        tabs
    }

    /// The templates `tab` lists, in the language chosen and matching the
    /// search: best first in the matches, in title order in a category.
    pub fn visible(&self, tab: Tab) -> Vec<&ServiceTemplate> {
        let lang_ok = |t: &ServiceTemplate| self.lang.as_deref().is_none_or(|l| t.lang == l);
        match tab {
            Tab::Matches => match &self.search {
                Some(Search {
                    results: Loading::Ready(ids),
                    ..
                }) => ids
                    .iter()
                    .filter_map(|id| self.templates.iter().find(|t| &t.id == id))
                    .filter(|t| lang_ok(t))
                    .collect(),
                _ => Vec::new(),
            },
            Tab::Category(category) => self
                .templates
                .iter()
                .filter(|t| Category::of(t) == category && lang_ok(t) && self.searched(t))
                .collect(),
        }
    }

    /// Whether `t` is among what the search found: the platform's matches
    /// once they are in, and until then the templates whose text has every
    /// word typed.
    fn searched(&self, t: &ServiceTemplate) -> bool {
        if let Some(Search {
            results: Loading::Ready(ids),
            ..
        }) = &self.search
        {
            return ids.contains(&t.id);
        }
        let words: Vec<String> = self
            .query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        if words.is_empty() {
            return true;
        }
        let text = format!(
            "{} {} {} {} {}",
            t.title,
            t.id,
            t.description,
            t.framework,
            t.tags.join(" ")
        )
        .to_lowercase();
        words.iter().all(|w| text.contains(w.as_str()))
    }

    /// How many templates of `lang` there are, or of every language for
    /// `None`, regardless of the tab and the search.
    pub fn count_in(&self, lang: Option<&str>) -> usize {
        self.templates
            .iter()
            .filter(|t| lang.is_none_or(|l| t.lang == l))
            .count()
    }

    /// The highlighted row of the tab shown.
    pub fn index(&self) -> usize {
        let len = self.visible(self.tab).len();
        self.selected
            .get(&self.tab)
            .copied()
            .unwrap_or(0)
            .min(len.saturating_sub(1))
    }

    /// The highlighted template, if the tab shown has any.
    pub fn current(&self) -> Option<&ServiceTemplate> {
        self.visible(self.tab).get(self.index()).copied()
    }

    /// The highlighted template's preview, once it is fetched.
    pub fn current_preview(&self) -> Option<&Loading<Preview>> {
        self.current().and_then(|t| self.previews.get(&t.id))
    }

    /// The templates worth fetching now: the highlighted one and its
    /// neighbours, of those not fetched or being fetched yet.
    pub fn wanted(&self) -> Vec<String> {
        let shown = self.visible(self.tab);
        let at = self.index();
        [Some(at), at.checked_sub(1), Some(at + 1)]
            .into_iter()
            .flatten()
            .filter_map(|i| shown.get(i))
            .map(|t| t.id.clone())
            .filter(|id| !self.previews.contains_key(id))
            .collect()
    }

    /// Whether the secret called `name` (a service's own when `service` is
    /// set) already has a value.
    pub fn secret_set(&self, name: &str, service: Option<&str>) -> bool {
        self.secrets
            .iter()
            .any(|(n, s)| n == name && s.as_deref() == service)
    }

    /// Records the platform's matches for `query` in `lang`, if that is
    /// still the search: an answer to one the user has since changed is
    /// dropped.
    pub fn search_done(
        &mut self,
        query: &str,
        lang: Option<&str>,
        results: Result<Vec<ServiceTemplate>, String>,
    ) {
        let Some(search) = &mut self.search else {
            return;
        };
        if search.query != query || search.lang.as_deref() != lang {
            return;
        }
        search.results = match results {
            Ok(found) => Loading::Ready(found.into_iter().map(|t| t.id).collect()),
            Err(err) => Loading::Failed(err),
        };
        self.selected.insert(Tab::Matches, 0);
    }

    /// Applies a key press, returning what the loop has to do about it.
    pub fn handle(&mut self, key: KeyEvent) -> Option<Action> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Some(Action::Quit);
        }
        match std::mem::replace(&mut self.mode, Mode::Browse) {
            Mode::Browse => self.browse_key(key),
            Mode::Typing => {
                self.mode = Mode::Typing;
                self.typing_key(key)
            }
            Mode::Language { cursor } => {
                self.mode = Mode::Language { cursor };
                self.language_key(key)
            }
            Mode::Details => {
                self.mode = Mode::Details;
                self.details_key(key)
            }
            Mode::Files(view) => {
                self.mode = Mode::Files(view);
                self.files_key(key)
            }
            Mode::Name(form) => {
                self.mode = Mode::Name(form);
                self.name_key(key)
            }
            // Any key closes the help.
            Mode::Help => None,
        }
    }

    fn browse_key(&mut self, key: KeyEvent) -> Option<Action> {
        if self.move_key(key) {
            return None;
        }
        match key.code {
            KeyCode::Esc if self.search.is_some() || !self.query.is_empty() => self.clear_search(),
            KeyCode::Esc | KeyCode::Char('q') => return Some(Action::Quit),
            KeyCode::Enter => self.open_name(Back::Browse),
            KeyCode::Right if self.compact => {
                if self.current().is_some() {
                    self.mode = Mode::Details;
                }
            }
            KeyCode::Right => self.open_files(false),
            KeyCode::Char('/') => self.mode = Mode::Typing,
            KeyCode::Char('l') => self.open_language(),
            KeyCode::Char('x') => return self.set_lang(None),
            KeyCode::Char('?') => self.mode = Mode::Help,
            _ => {}
        }
        None
    }

    /// The keys that move through the list and between tabs, wherever the
    /// list is shown. Whether `key` was one.
    fn move_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Down | KeyCode::Char('j')
                if key.code == KeyCode::Down || self.typing_free() =>
            {
                self.step(1)
            }
            KeyCode::Up | KeyCode::Char('k') if key.code == KeyCode::Up || self.typing_free() => {
                self.step(-1)
            }
            KeyCode::PageDown => self.step(10),
            KeyCode::PageUp => self.step(-10),
            KeyCode::Home => self.step(isize::MIN / 2),
            KeyCode::End => self.step(isize::MAX / 2),
            KeyCode::Tab => self.switch(true),
            KeyCode::BackTab => self.switch(false),
            KeyCode::Char(c @ '1'..='3') if self.typing_free() => {
                self.tab = Tab::Category(Category::ALL[c as usize - '1' as usize]);
            }
            _ => return false,
        }
        true
    }

    /// Whether letters are keys rather than text being typed.
    fn typing_free(&self) -> bool {
        !matches!(self.mode, Mode::Typing)
    }

    fn typing_key(&mut self, key: KeyEvent) -> Option<Action> {
        if self.move_key(key) {
            return None;
        }
        match key.code {
            KeyCode::Esc => {
                self.clear_search();
                self.mode = Mode::Browse;
            }
            KeyCode::Enter => {
                self.mode = Mode::Browse;
                return self.submit();
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.query_changed();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.query.clear();
                self.query_changed();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.query.push(c);
                self.query_changed();
            }
            _ => {}
        }
        None
    }

    /// Sends the search line to the platform, or clears the search when it's
    /// empty.
    fn submit(&mut self) -> Option<Action> {
        let (query, _) = catalog::normalize_query(&self.query);
        if query.is_empty() {
            self.clear_search();
            return None;
        }
        self.query = query.clone();
        self.search = Some(Search {
            query: query.clone(),
            lang: self.lang.clone(),
            results: Loading::Pending,
        });
        self.tab = Tab::Matches;
        self.selected.insert(Tab::Matches, 0);
        Some(Action::Search {
            query,
            lang: self.lang.clone(),
        })
    }

    /// The search line changed: a search sent before no longer stands.
    fn query_changed(&mut self) {
        if self.search.take().is_some() && self.tab == Tab::Matches {
            self.tab = Tab::Category(Category::Integration);
        }
    }

    fn clear_search(&mut self) {
        self.query.clear();
        self.query_changed();
    }

    fn language_key(&mut self, key: KeyEvent) -> Option<Action> {
        let Mode::Language { cursor } = &mut self.mode else {
            return None;
        };
        let chosen = match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                *cursor = cursor.saturating_sub(1);
                return None;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                *cursor = (*cursor + 1).min(LANGS.len());
                return None;
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                cursor.checked_sub(1).map(|i| LANGS[i].to_owned())
            }
            KeyCode::Char('x') => None,
            KeyCode::Esc | KeyCode::Char('l') | KeyCode::Char('q') => {
                self.mode = Mode::Browse;
                return None;
            }
            _ => return None,
        };
        self.mode = Mode::Browse;
        self.set_lang(chosen)
    }

    /// Filters by `lang`. A search standing is sent again in it, since the
    /// platform matched the description in the language it was sent in.
    fn set_lang(&mut self, lang: Option<String>) -> Option<Action> {
        if self.lang == lang {
            return None;
        }
        self.lang = lang.clone();
        let search = self.search.as_mut()?;
        search.lang = lang.clone();
        search.results = Loading::Pending;
        self.selected.insert(Tab::Matches, 0);
        Some(Action::Search {
            query: search.query.clone(),
            lang,
        })
    }

    fn open_language(&mut self) {
        let cursor = self
            .lang
            .as_deref()
            .and_then(|l| LANGS.iter().position(|&x| x == l))
            .map_or(0, |i| i + 1);
        self.mode = Mode::Language { cursor };
    }

    fn details_key(&mut self, key: KeyEvent) -> Option<Action> {
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::Enter => self.open_name(Back::Details),
            KeyCode::Tab | KeyCode::Right => self.open_files(true),
            KeyCode::Left | KeyCode::Esc => self.mode = Mode::Browse,
            KeyCode::Char('q') => return Some(Action::Quit),
            _ => {}
        }
        None
    }

    fn open_files(&mut self, from_details: bool) {
        if !matches!(self.current_preview(), Some(Loading::Ready(_))) {
            return;
        }
        self.mode = Mode::Files(FilesView {
            file: 0,
            scroll: 0,
            note: None,
            from_details,
        });
    }

    fn files_key(&mut self, key: KeyEvent) -> Option<Action> {
        let Mode::Files(mut view) = self.mode else {
            return None;
        };
        let Some(Loading::Ready(preview)) = self.current_preview() else {
            self.mode = Mode::Browse;
            return None;
        };
        let files = preview.files.len().max(1);
        let file = preview.files.get(view.file);
        let last = file.map_or(0, |f| f.lines.len().saturating_sub(1));
        let page = self.viewport.max(1);
        let at = view.scroll;
        let scroll_to = match key.code {
            KeyCode::Down | KeyCode::Char('j') => Some(at + 1),
            KeyCode::Up | KeyCode::Char('k') => Some(at.saturating_sub(1)),
            KeyCode::PageDown | KeyCode::Char(' ') => Some(at + page),
            KeyCode::PageUp => Some(at.saturating_sub(page)),
            KeyCode::Home => Some(0),
            KeyCode::End => Some(last),
            _ => None,
        };
        if let Some(to) = scroll_to {
            view.scroll = to.min(last);
            view.note = None;
            self.mode = Mode::Files(view);
            return None;
        }
        match key.code {
            KeyCode::Tab => {
                view = FilesView {
                    file: (view.file + 1) % files,
                    scroll: 0,
                    note: None,
                    ..view
                }
            }
            KeyCode::BackTab => {
                view = FilesView {
                    file: (view.file + files - 1) % files,
                    scroll: 0,
                    note: None,
                    ..view
                }
            }
            KeyCode::Char('n') => {
                let after = view.note.map_or(view.scroll, |n| n + 1);
                let next = file.and_then(|f| f.notes.range(after..).next().map(|(&l, _)| l));
                if let Some(line) = next {
                    view.note = Some(line);
                    view.scroll = line.saturating_sub(3);
                }
            }
            KeyCode::Enter => {
                self.open_name(Back::Files(view));
                return None;
            }
            KeyCode::Left | KeyCode::Esc => {
                self.mode = if view.from_details {
                    Mode::Details
                } else {
                    Mode::Browse
                };
                return None;
            }
            KeyCode::Char('q') => return Some(Action::Quit),
            _ => {}
        }
        self.mode = Mode::Files(view);
        None
    }

    fn open_name(&mut self, back: Back) {
        let Some(t) = self.current() else {
            self.mode = back.mode();
            return;
        };
        let name = self
            .ctx
            .name
            .clone()
            .unwrap_or_else(|| suggested_name(&t.id));
        let (dir, dir_edited) = match &self.ctx.dir {
            Some(dir) => (dir.display().to_string(), true),
            None => (name.clone(), false),
        };
        self.mode = Mode::Name(NameForm {
            id: t.id.clone(),
            name,
            dir,
            dir_edited,
            field: Field::Name,
            back,
        });
    }

    fn name_key(&mut self, key: KeyEvent) -> Option<Action> {
        let Mode::Name(form) = &mut self.mode else {
            return None;
        };
        match key.code {
            KeyCode::Esc => {
                self.mode = form.back.mode();
                return None;
            }
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down => {
                form.field = match form.field {
                    Field::Name => Field::Dir,
                    Field::Dir => Field::Name,
                };
            }
            KeyCode::Backspace => match form.field {
                Field::Name => {
                    form.name.pop();
                    form.follow();
                }
                Field::Dir => {
                    form.dir.pop();
                    form.dir_edited = true;
                }
            },
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                match form.field {
                    Field::Name => {
                        form.name.push(c);
                        form.follow();
                    }
                    Field::Dir => {
                        form.dir.push(c);
                        form.dir_edited = true;
                    }
                }
            }
            KeyCode::Enter => {
                let (Ok(()), Ok(_)) = (self.name_check(), self.dir_check()) else {
                    return None;
                };
                let Mode::Name(form) = &self.mode else {
                    return None;
                };
                return Some(Action::Pick(Picked {
                    id: form.id.clone(),
                    name: form.name.clone(),
                    dir: self.ctx.cwd.join(&form.dir),
                }));
            }
            _ => {}
        }
        None
    }

    /// Whether the name being typed can be the new service's.
    pub fn name_check(&self) -> Result<(), String> {
        let Mode::Name(form) = &self.mode else {
            return Ok(());
        };
        catalog::check_service_name(&form.name, &self.ctx.existing).map_err(|e| e.to_string())
    }

    /// Whether the directory being typed can hold the new service.
    pub fn dir_check(&self) -> Result<PathBuf, String> {
        let Mode::Name(form) = &self.mode else {
            return Err(String::new());
        };
        if form.dir.trim().is_empty() {
            return Err("enter a directory".to_owned());
        }
        catalog::check_dir(&self.ctx.cwd.join(&form.dir), &self.ctx.app_root)
            .map_err(|e| e.to_string())
    }

    fn step(&mut self, by: isize) {
        let len = self.visible(self.tab).len();
        if len == 0 {
            return;
        }
        let at = self.index() as isize;
        self.selected
            .insert(self.tab, (at + by).clamp(0, len as isize - 1) as usize);
    }

    fn switch(&mut self, forward: bool) {
        let tabs = self.tabs();
        let at = tabs.iter().position(|&t| t == self.tab).unwrap_or(0);
        let n = tabs.len();
        self.tab = tabs[if forward {
            (at + 1) % n
        } else {
            (at + n - 1) % n
        }];
    }
}

impl NameForm {
    /// Keeps the directory named after the service until it is typed into.
    fn follow(&mut self) {
        if !self.dir_edited {
            self.dir = self.name.clone();
        }
    }
}

impl Back {
    fn mode(self) -> Mode {
        match self {
            Back::Browse => Mode::Browse,
            Back::Details => Mode::Details,
            Back::Files(view) => Mode::Files(view),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::catalog::tests::template;

    fn templates() -> Vec<ServiceTemplate> {
        vec![
            template("typescript-stripe", "Stripe", "typescript", "integration"),
            template("go-slack-bot", "Slack Bot", "go", "integration"),
            template("python-fastapi", "FastAPI", "python", "framework"),
            template("python-django", "Django", "python", "framework"),
            template("go-url-shortener", "URL Shortener", "go", "demo"),
        ]
    }

    fn state(describe: Option<&str>) -> (State, Option<Action>, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Context {
            app_root: tmp.path().to_path_buf(),
            cwd: tmp.path().to_path_buf(),
            existing: ["users".to_owned()].into(),
            name: None,
            dir: None,
        };
        let (state, action) =
            State::new(&templates(), ctx, None, None, describe.map(str::to_owned));
        (state, action, tmp)
    }

    fn press(s: &mut State, code: KeyCode) -> Option<Action> {
        s.handle(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn typed(s: &mut State, text: &str) {
        for c in text.chars() {
            press(s, KeyCode::Char(c));
        }
    }

    fn ids(s: &State, tab: Tab) -> Vec<&str> {
        s.visible(tab).iter().map(|t| t.id.as_str()).collect()
    }

    #[test]
    fn tabs_are_categories_and_keep_their_place() {
        let (mut s, action, _tmp) = state(None);
        assert_eq!(action, None);
        assert_eq!(s.tab, Tab::Category(Category::Integration));
        assert_eq!(s.tabs().len(), 3);
        // Sorted by title: Slack Bot, then Stripe.
        assert_eq!(s.current().unwrap().id, "go-slack-bot");
        press(&mut s, KeyCode::Down);
        press(&mut s, KeyCode::Down); // stops at the end
        assert_eq!(s.current().unwrap().id, "typescript-stripe");

        press(&mut s, KeyCode::Tab);
        assert_eq!(s.current().unwrap().id, "python-django");
        press(&mut s, KeyCode::Char('3'));
        assert_eq!(s.current().unwrap().id, "go-url-shortener");
        press(&mut s, KeyCode::Tab); // wraps around
        assert_eq!(s.current().unwrap().id, "typescript-stripe");
    }

    #[test]
    fn language_is_the_only_filter() {
        let (mut s, _, _tmp) = state(None);
        press(&mut s, KeyCode::Char('l'));
        assert!(matches!(s.mode, Mode::Language { cursor: 0 }));
        // any, go, typescript, python
        for _ in 0..3 {
            press(&mut s, KeyCode::Down);
        }
        press(&mut s, KeyCode::Enter);
        assert_eq!(s.lang.as_deref(), Some("python"));
        assert!(ids(&s, Tab::Category(Category::Integration)).is_empty());
        assert_eq!(
            ids(&s, Tab::Category(Category::Framework)),
            vec!["python-django", "python-fastapi"]
        );
        assert_eq!(s.count_in(Some("go")), 2);
        press(&mut s, KeyCode::Char('x'));
        assert_eq!(s.lang, None);
    }

    #[test]
    fn typing_filters_and_enter_searches_into_a_matches_tab() {
        let (mut s, _, _tmp) = state(None);
        press(&mut s, KeyCode::Char('/'));
        typed(&mut s, "slack");
        // Letters are text while typing, not keys.
        assert!(matches!(s.mode, Mode::Typing));
        assert_eq!(
            ids(&s, Tab::Category(Category::Integration)),
            vec!["go-slack-bot"]
        );

        let action = press(&mut s, KeyCode::Enter);
        assert_eq!(
            action,
            Some(Action::Search {
                query: "slack".into(),
                lang: None
            })
        );
        assert_eq!(s.tab, Tab::Matches);
        assert_eq!(s.tabs()[0], Tab::Matches);
        s.search_done(
            "slack",
            None,
            Ok(vec![
                template("go-url-shortener", "", "go", "demo"),
                template("typescript-stripe", "", "typescript", "integration"),
            ]),
        );
        // Best first in the matches; the categories count what matched.
        assert_eq!(
            ids(&s, Tab::Matches),
            vec!["go-url-shortener", "typescript-stripe"]
        );
        assert_eq!(
            ids(&s, Tab::Category(Category::Integration)),
            vec!["typescript-stripe"]
        );

        // Escape clears the search, and the next one quits.
        assert_eq!(press(&mut s, KeyCode::Esc), None);
        assert!(s.search.is_none() && s.query.is_empty());
        assert_ne!(s.tab, Tab::Matches);
        assert_eq!(press(&mut s, KeyCode::Esc), Some(Action::Quit));
    }

    #[test]
    fn changing_the_language_searches_again_in_it() {
        let (mut s, _, _tmp) = state(None);
        press(&mut s, KeyCode::Char('/'));
        typed(&mut s, "a bot");
        press(&mut s, KeyCode::Enter);
        s.search_done(
            "a bot",
            None,
            Ok(vec![template("go-slack-bot", "", "go", "integration")]),
        );
        assert_eq!(ids(&s, Tab::Matches), vec!["go-slack-bot"]);

        // python: any, go, typescript, python
        press(&mut s, KeyCode::Char('l'));
        for _ in 0..3 {
            press(&mut s, KeyCode::Down);
        }
        assert_eq!(
            press(&mut s, KeyCode::Enter),
            Some(Action::Search {
                query: "a bot".into(),
                lang: Some("python".into())
            })
        );
        assert_eq!(s.tab, Tab::Matches);
        assert!(matches!(
            s.search.as_ref().map(|s| &s.results),
            Some(Loading::Pending)
        ));
        // A late answer from before the change is dropped; the new one counts.
        s.search_done(
            "a bot",
            None,
            Ok(vec![template("go-slack-bot", "", "go", "integration")]),
        );
        assert!(ids(&s, Tab::Matches).is_empty());
        s.search_done(
            "a bot",
            Some("python"),
            Ok(vec![template("python-django", "", "python", "framework")]),
        );
        assert_eq!(ids(&s, Tab::Matches), vec!["python-django"]);

        // x searches every language again; choosing the same one doesn't.
        assert_eq!(
            press(&mut s, KeyCode::Char('x')),
            Some(Action::Search {
                query: "a bot".into(),
                lang: None
            })
        );
        assert_eq!(press(&mut s, KeyCode::Char('x')), None);
    }

    #[test]
    fn a_description_on_the_command_line_opens_on_its_matches() {
        let (s, action, _tmp) = state(Some("  send   email "));
        assert_eq!(
            action,
            Some(Action::Search {
                query: "send email".into(),
                lang: None
            })
        );
        assert_eq!(s.tab, Tab::Matches);
    }

    #[test]
    fn names_the_service_before_picking_it() {
        let (mut s, _, tmp) = state(None);
        press(&mut s, KeyCode::Down); // Stripe
        press(&mut s, KeyCode::Enter);
        let Mode::Name(form) = &s.mode else {
            panic!("not naming");
        };
        assert_eq!(
            (form.name.as_str(), form.dir.as_str()),
            ("stripe", "stripe")
        );

        // The directory follows the name until it is typed into.
        for _ in 0..6 {
            press(&mut s, KeyCode::Backspace);
        }
        typed(&mut s, "users");
        assert!(s.name_check().unwrap_err().contains("already has"));
        assert_eq!(press(&mut s, KeyCode::Enter), None);
        for _ in 0..5 {
            press(&mut s, KeyCode::Backspace);
        }
        typed(&mut s, "payments");
        press(&mut s, KeyCode::Tab);
        typed(&mut s, "_svc");
        assert_eq!(
            press(&mut s, KeyCode::Enter),
            Some(Action::Pick(Picked {
                id: "typescript-stripe".into(),
                name: "payments".into(),
                dir: tmp.path().join("payments_svc"),
            }))
        );
    }

    #[test]
    fn escape_leaves_the_name_form_for_where_it_came_from() {
        let (mut s, _, _tmp) = state(None);
        s.compact = true;
        press(&mut s, KeyCode::Right);
        assert!(matches!(s.mode, Mode::Details));
        press(&mut s, KeyCode::Enter);
        assert!(matches!(s.mode, Mode::Name(_)));
        press(&mut s, KeyCode::Esc);
        assert!(matches!(s.mode, Mode::Details));
        press(&mut s, KeyCode::Left);
        assert!(matches!(s.mode, Mode::Browse));
    }

    #[test]
    fn prefetches_the_highlighted_template_and_its_neighbours() {
        let (mut s, _, _tmp) = state(None);
        assert_eq!(s.wanted(), vec!["go-slack-bot", "typescript-stripe"]);
        s.previews.insert("go-slack-bot".into(), Loading::Pending);
        press(&mut s, KeyCode::Down);
        assert_eq!(s.wanted(), vec!["typescript-stripe"]);
    }
}
