//! The full-screen template picker of `encore service new`.
//!
//! A tab per category, with the language as the only filter. Typing after `/`
//! narrows the list as you type; ⏎ sends the text to the platform to be
//! matched as a description, and the matches open in a tab of their own. The
//! highlighted template is previewed: what it would add to the app and its
//! files, with the service's name filled in ([`preview`]). ⏎ on a template
//! asks for the service's name and directory, and the picker returns them for
//! `encore service new` to create the service, printing what it did to the
//! terminal's scrollback as it always has.
//!
//! [`state`] holds what is shown and handles the keys, [`view`] draws it, and
//! [`run`] drives the two on the terminal, fetching in the background.

pub(crate) mod preview;
mod state;
mod view;

use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use crossterm::event::{self, Event};
use encore_platform::service_templates::{FetchedTemplate, ServiceTemplate};

use self::preview::{Preview, suggested_name};
use self::state::{Action, Loading, State};
use super::catalog::{Category, Finder};
use super::setup::Sdk;

pub use self::state::{Context, Picked};

/// The template chosen, the service it is to become, and the template's files
/// when the picker already fetched them.
pub struct Choice {
    pub picked: Picked,
    pub fetched: Option<FetchedTemplate>,
}

/// How the picker starts: the language and category to show, and a
/// description to search for straight away.
pub struct Start {
    pub lang: Option<String>,
    pub category: Option<Category>,
    pub describe: Option<String>,
}

/// Whether the terminal is big enough for the picker. When it isn't, the
/// templates are listed as text instead.
pub fn fits() -> bool {
    crossterm::terminal::size()
        .is_ok_and(|(cols, rows)| cols >= view::MIN_COLS && rows >= view::MIN_ROWS)
}

/// The size the picker needs, for saying so.
pub fn min_size() -> (u16, u16) {
    (view::MIN_COLS, view::MIN_ROWS)
}

/// What the background tasks report back.
enum Msg {
    Preview(String, Result<Box<Preview>, String>),
    Search(String, Option<String>, Result<Vec<ServiceTemplate>, String>),
    Secrets(Vec<(String, Option<String>)>),
}

/// Runs the picker over `templates` until a template is chosen (`Some`) or the
/// user leaves (`None`). The terminal is restored on return, and by ratatui's
/// panic hook if the picker panics.
pub fn run(
    rt: &tokio::runtime::Runtime,
    finder: Arc<Finder>,
    templates: &[ServiceTemplate],
    ctx: Context,
    start: Start,
    socket_path: PathBuf,
) -> anyhow::Result<Option<Choice>> {
    let (tx, rx) = mpsc::channel::<Msg>();
    let sdk = Sdk::current();
    let app_root = ctx.app_root.clone();
    let (mut state, first) = State::new(templates, ctx, start.lang, start.category, start.describe);

    {
        let tx = tx.clone();
        rt.spawn(async move {
            let secrets = super::secret_values(&socket_path, &app_root).await;
            let _ = tx.send(Msg::Secrets(secrets));
        });
    }
    let search = |query: String, lang: Option<String>| {
        let (finder, tx) = (finder.clone(), tx.clone());
        rt.spawn(async move {
            let found = finder
                .search_in(&query, lang.as_deref(), None)
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = tx.send(Msg::Search(query, lang, found));
        });
    };
    let fetch = |id: String| {
        let (finder, tx, sdk) = (finder.clone(), tx.clone(), sdk.clone());
        rt.spawn(async move {
            let result = match finder.fetch(&id).await {
                Ok(fetched) => {
                    let name = suggested_name(&id);
                    tokio::task::spawn_blocking(move || {
                        Box::new(preview::build(fetched, &name, &sdk))
                    })
                    .await
                    .map_err(|err| format!("{err}"))
                }
                Err(err) => Err(format!("{err:#}")),
            };
            let _ = tx.send(Msg::Preview(id, result));
        });
    };
    if let Some(Action::Search { query, lang }) = first {
        search(query, lang);
    }

    // Before anything reads input: the terminal answers on stdin.
    view::theme::detect();
    let mut terminal = ratatui::init();
    let outcome = (|| -> anyhow::Result<Option<Picked>> {
        let mut tick = 0usize;
        loop {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    Msg::Preview(id, result) => {
                        let loaded = match result {
                            Ok(preview) => Loading::Ready(*preview),
                            Err(err) => Loading::Failed(err),
                        };
                        state.previews.insert(id, loaded);
                    }
                    Msg::Search(query, lang, found) => {
                        state.search_done(&query, lang.as_deref(), found)
                    }
                    Msg::Secrets(secrets) => state.secrets = secrets,
                }
            }
            for id in state.wanted() {
                state.previews.insert(id.clone(), Loading::Pending);
                fetch(id);
            }

            terminal.draw(|frame| {
                view::render(&mut state, frame, tick);
                view::theme::adapt(frame.buffer_mut());
            })?;

            if !event::poll(Duration::from_millis(100))? {
                tick += 1;
                continue;
            }
            if let Event::Key(key) = event::read()? {
                match state.handle(key) {
                    Some(Action::Quit) => return Ok(None),
                    Some(Action::Pick(picked)) => return Ok(Some(picked)),
                    Some(Action::Search { query, lang }) => search(query, lang),
                    None => {}
                }
            }
        }
    })();
    ratatui::restore();

    Ok(outcome?.map(|picked| {
        let fetched = match state.previews.remove(&picked.id) {
            Some(Loading::Ready(preview)) => Some(preview.fetched),
            _ => None,
        };
        Choice { picked, fetched }
    }))
}
