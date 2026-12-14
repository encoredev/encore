//! The apps on this machine, and the checkouts of each.
//!
//! An app's local data is kept under a name: its Postgres container and
//! volume, its telemetry database, its object store. That name used to be
//! worked out each time it was needed — the Encore Cloud id of a linked app,
//! the name of an unlinked one's directory — and so it changed whenever what
//! it was worked out from did. Two unrelated apps in directories of the same
//! name shared their databases; renaming a directory, or linking the app,
//! left its data behind under the old name.
//!
//! So the daemon remembers instead. The first time it sees an app it gives it
//! a **storage key**, and the key is never changed and never given to another
//! app. Everything kept for the app is kept under its key.
//!
//! Which app a checkout is follows from one of two things:
//!
//! - **A linked checkout belongs to its Encore Cloud app.** Every checkout
//!   whose `encore.app.json` names the same app is that app, whatever repository
//!   it is in.
//! - **An unlinked checkout belongs to its repository.** It is recognised by
//!   where it is, then by the breadcrumb left in it the last time (so a
//!   directory that was moved or renamed is still known), then by the
//!   repository it shares with a checkout already known (so a new worktree is
//!   the same app). Failing all three it is a new app, unrelated to any other.
//!
//! A checkout of an app is a **workspace**, with a name unique within the app:
//! what version control calls it — `default` for the main one — or, when
//! another checkout already has that name, the name of its directory. Unless
//! `.encore/workspace` says otherwise the name is also the checkout's infra
//! namespace, so each has databases of its own.
//!
//! The app's id, as shown and as written in an `<app-id>#<workspace>`
//! reference, is its Encore Cloud id once it has one and its key until then.
//! Linking an app changes its id and nothing else.
//!
//! The registry is the daemon's, and there is one daemon: [`install`] makes
//! it the process's, and [`identify`] is what everything asks. A process that
//! has not installed one — a test, the CLI — gets the answer that needs no
//! memory ([`Identity::derived`]), which is the one a registry gives an app it
//! has never seen and that shares its name with no other.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use encore_lib::manifest::{AppManifest, Manifest, WorkspaceManifest};
use encore_migrate::rusqlite::{self, Connection};
use serde::{Deserialize, Serialize};

use super::infra::postgres::{ClusterId, ClusterType};
use super::run::namespace::{self, Checkout, DEFAULT_WORKTREE};
use super::store::{DaemonStore, StoreError, opt};

/// Which app a checkout is, and which checkout of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// The app root, canonical.
    pub app_root: PathBuf,
    /// The app's storage key: what its local data is kept under.
    pub key: String,
    /// The app's Encore Cloud id, if it is linked.
    pub cloud_id: Option<String>,
    /// The checkout's name, unique within the app.
    pub workspace: String,
    /// The checkout's infra namespace: what `.encore/workspace` sets, else
    /// the workspace's name.
    pub namespace: String,
}

impl Identity {
    /// The app's id: its Encore Cloud id when it has one, else its key.
    pub fn app_id(&self) -> &str {
        self.cloud_id.as_deref().unwrap_or(&self.key)
    }

    /// The `(app, namespace)` the checkout's local infra of kind `typ` is
    /// isolated by.
    pub fn cluster(&self, typ: ClusterType) -> ClusterId {
        ClusterId::with_namespace(self.key.clone(), self.namespace.clone(), typ)
    }

    /// The reference that names this checkout: `<app-id>#<workspace>`, or the
    /// id alone for the `default` workspace.
    pub fn app_ref(&self) -> String {
        if self.workspace == DEFAULT_WORKTREE {
            self.app_id().to_string()
        } else {
            format!("{}#{}", self.app_id(), self.workspace)
        }
    }

    /// The identity that follows from the checkout alone, with nothing
    /// remembered: keyed by the app's Encore Cloud id, or its directory's
    /// name, and named as version control names it.
    pub fn derived(app_root: &Path) -> Self {
        let manifest = load_manifest(app_root);
        let workspace = namespace::current_worktree(app_root).name;
        Self {
            // From the path as given: the name of a symlink to an app is the
            // name the app was reached by.
            key: namespace::infra_app_id(app_root, &manifest),
            cloud_id: cloud_id(&manifest).map(str::to_string),
            namespace: infra_namespace(&manifest, &workspace),
            workspace,
            app_root: canonical(app_root),
        }
    }
}

/// An app the registry knows, with the checkouts of it that are still there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppEntry {
    pub key: String,
    pub cloud_id: Option<String>,
    /// Never empty, and ordered by name.
    pub workspaces: Vec<WorkspaceEntry>,
}

impl AppEntry {
    /// See [`Identity::app_id`].
    pub fn app_id(&self) -> &str {
        self.cloud_id.as_deref().unwrap_or(&self.key)
    }
}

/// A checkout the registry knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceEntry {
    pub app_key: String,
    /// See [`Identity::app_id`].
    pub app_id: String,
    pub name: String,
    pub root: String,
    /// `git`, `jj` or `none`.
    pub vcs: String,
    pub last_seen_at: String,
}

/// See the module docs.
pub struct AppRegistry {
    store: Arc<DaemonStore>,
    /// What the developer should be told about a checkout, by its root, the
    /// next time something of theirs is there to tell them.
    notices: Mutex<HashMap<PathBuf, String>>,
}

static INSTALLED: OnceLock<Arc<AppRegistry>> = OnceLock::new();

/// Makes the registry over `store` the one [`identify`] asks, for the rest of
/// the process. Only the daemon calls this, once.
pub fn install(store: Arc<DaemonStore>) {
    let _ = INSTALLED.set(Arc::new(AppRegistry::new(store)));
}

/// The registry [`install`] installed, if one was.
pub fn installed() -> Option<&'static Arc<AppRegistry>> {
    INSTALLED.get()
}

/// Which app the checkout at `app_root` is. See the module docs.
pub fn identify(app_root: &Path) -> Identity {
    match installed() {
        Some(registry) => registry.identify(app_root),
        None => Identity::derived(app_root),
    }
}

/// [`identify`], for something about to use the checkout: it is also noted as
/// seen now.
pub fn track(app_root: &Path) -> Identity {
    match installed() {
        Some(registry) => registry.track(app_root),
        None => Identity::derived(app_root),
    }
}

/// Whether the checkout at `root` holds the breadcrumb of the workspace
/// `workspace` of the app with storage key `key`: it is still that checkout,
/// though its app's files may be gone. The breadcrumb is never committed, so
/// another checkout made at the same path later has none of it.
pub fn holds_breadcrumb(root: &Path, key: &str, workspace: &str) -> bool {
    Breadcrumb::read(root)
        .is_some_and(|crumb| crumb.key == key && crumb.workspace == workspace && crumb.is_for(root))
}

/// See [`AppRegistry::take_notice`].
pub fn take_notice(app_root: &Path) -> Option<String> {
    installed()?.take_notice(app_root)
}

impl AppRegistry {
    pub fn new(store: Arc<DaemonStore>) -> Self {
        Self {
            store,
            notices: Mutex::default(),
        }
    }

    /// The management database the registry is kept in.
    pub(crate) fn store(&self) -> &Arc<DaemonStore> {
        &self.store
    }

    /// Which app the checkout at `app_root` is, registering it if this is the
    /// first it is seen.
    pub fn identify(&self, app_root: &Path) -> Identity {
        self.registered(app_root)
            .unwrap_or_else(|| Identity::derived(app_root))
    }

    /// [`identify`](Self::identify), for something about to use the checkout:
    /// it is noted as seen now, with the repository it is in now, and its
    /// breadcrumb is made sure of.
    pub fn track(&self, app_root: &Path) -> Identity {
        let Some(identity) = self.registered(app_root) else {
            return Identity::derived(app_root);
        };
        let root = identity.app_root.to_string_lossy();
        // Looked at again each time, where the name it was given is not: an
        // app is often run before its directory is made a repository, and a
        // worktree of it is known for one by the repository recorded here.
        let checkout = namespace::checkout(&identity.app_root);
        let seen = self.store.transaction(|tx| {
            tx.execute(
                "UPDATE workspace SET last_seen_at = datetime('now'), vcs = ?2, repo = ?3 \
                 WHERE root = ?1",
                rusqlite::params![
                    root,
                    checkout.worktree.vcs.as_str(),
                    checkout.repo.as_deref().unwrap_or(""),
                ],
            )?;
            Ok(())
        });
        if let Err(err) = seen {
            tracing::warn!(error = %err, "could not note the app as seen");
        }
        // Only for an answer that is the registry's: a breadcrumb naming a
        // key the app does not have would be believed later.
        Breadcrumb::of(&identity).leave(&identity.app_root);
        identity
    }

    /// The checkout's identity as the registry has it, or `None` when it has
    /// none to give: `app_root` is not an app, or the database failed.
    fn registered(&self, app_root: &Path) -> Option<Identity> {
        let root = canonical(app_root);
        // Only an app is registered. Anything else is given an answer and
        // then forgotten: a path that was mistyped is not an app to list.
        if !is_app(&root) {
            return None;
        }
        let manifest = load_manifest(&root);
        match self.resolve(&root, &manifest) {
            Ok(found) => Some(Identity {
                namespace: infra_namespace(&manifest, &found.workspace),
                key: found.key,
                cloud_id: found.cloud_id,
                workspace: found.workspace,
                app_root: root,
            }),
            // The database is there to remember with. Without it the app is
            // still one that can be run, as what it looks like from here.
            Err(err) => {
                tracing::warn!(error = %err, app_root = %root.display(), "could not look the app up in the management database");
                None
            }
        }
    }

    /// What the developer should be told about the checkout at `app_root`,
    /// if anything, once: that it has become part of another app, and what
    /// became of the local data it had.
    pub fn take_notice(&self, app_root: &Path) -> Option<String> {
        self.notices
            .lock()
            .expect("app registry notices poisoned")
            .remove(&canonical(app_root))
    }

    /// Every app with a checkout that is still there, the most recently used
    /// first.
    ///
    /// A checkout whose directory is gone is dropped from the registry as it
    /// is found. Only the entry is: the app keeps its key and its local data,
    /// so a checkout that turns up again — a drive that was not mounted — is
    /// known by its breadcrumb and has its databases back.
    pub fn list(&self) -> Result<Vec<AppEntry>, StoreError> {
        let mut apps: Vec<(String, AppEntry)> = Vec::new();
        for (cloud_id, workspace) in self.present(None)? {
            let seen = workspace.last_seen_at.clone();
            match apps
                .iter_mut()
                .find(|(_, app)| app.key == workspace.app_key)
            {
                Some((last_seen, app)) => {
                    if seen > *last_seen {
                        *last_seen = seen;
                    }
                    app.workspaces.push(workspace);
                }
                None => apps.push((
                    seen,
                    AppEntry {
                        key: workspace.app_key.clone(),
                        cloud_id,
                        workspaces: vec![workspace],
                    },
                )),
            }
        }
        // `datetime('now')` sorts as text in the order it sorts as time.
        apps.sort_by(|(a_seen, a), (b_seen, b)| b_seen.cmp(a_seen).then(a.key.cmp(&b.key)));
        Ok(apps.into_iter().map(|(_, app)| app).collect())
    }

    /// The checkouts of the app with key `app_key` that are still there,
    /// ordered by name. Drops the ones that are not, as [`list`](Self::list)
    /// does.
    pub fn workspaces(&self, app_key: &str) -> Result<Vec<WorkspaceEntry>, StoreError> {
        Ok(self
            .present(Some(app_key))?
            .into_iter()
            .map(|(_, workspace)| workspace)
            .collect())
    }

    /// The checkout an `<app-id>#<workspace>` reference names. The id is the
    /// app's Encore Cloud id or its key: a reference written down before the
    /// app was linked still finds it.
    pub fn find(
        &self,
        app_id: &str,
        workspace: &str,
    ) -> Result<Option<WorkspaceEntry>, StoreError> {
        // Settled first, as for a listing: the root found is then the one the
        // checkout is known by, and not one migration 11 left. Whatever goes
        // by the root — forgetting the checkout, finding it open — finds it.
        let unsettled = self.store.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT a.key FROM app_registry a JOIN workspace w ON w.app_key = a.key \
                 WHERE (a.cloud_id = ?1 OR a.key = ?1) AND w.repo IS NULL",
            )?;
            let rows = stmt.query_map(rusqlite::params![app_id], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        if !unsettled.is_empty() {
            // It looks at the disk and runs version control, and the API asks
            // from an async request handler.
            blocking(|| unsettled.iter().try_for_each(|key| self.settle(Some(key))))?;
        }
        self.store.query(|conn| {
            opt(conn.query_row(
                &format!(
                    "{SELECT_WORKSPACE} WHERE (a.cloud_id = ?1 OR a.key = ?1) AND w.name = ?2 \
                     ORDER BY COALESCE(a.cloud_id = ?1, 0) DESC LIMIT 1"
                ),
                rusqlite::params![app_id, workspace],
                |r| row_to_workspace(r).map(|(_, workspace)| workspace),
            ))
        })
    }

    /// Drops the checkout at `root` from the registry, returning whether it
    /// was in it. Its app keeps its key and its local data, and the checkout
    /// is registered again — as the same app — the next time it is used.
    pub fn forget(&self, root: &Path) -> Result<bool, StoreError> {
        // A checkout that is gone has no canonical path to ask for: it is
        // then looked for as it was given.
        let root = canonical(root);
        // Rows not yet settled may be under other spellings of the root, and
        // one left would be moved back to it by the next listing.
        let recorded = self.recorded_elsewhere(&root)?;
        let root = root.to_string_lossy();
        self.store.transaction(|tx| {
            let mut dropped = 0;
            for root in std::iter::once(root.as_ref()).chain(recorded.iter().map(String::as_str)) {
                dropped += tx.execute(
                    "DELETE FROM workspace WHERE root = ?1",
                    rusqlite::params![root],
                )?;
            }
            Ok(dropped > 0)
        })
    }

    /// The checkouts that are still there, of one app or of every app, each
    /// with its app's Encore Cloud id; the rest are dropped.
    fn present(
        &self,
        app_key: Option<&str>,
    ) -> Result<Vec<(Option<String>, WorkspaceEntry)>, StoreError> {
        self.settle(app_key)?;
        let known = self.store.query(|conn| {
            let mut stmt = conn.prepare(&format!(
                "{SELECT_WORKSPACE} WHERE ?1 IS NULL OR w.app_key = ?1 ORDER BY w.name ASC"
            ))?;
            let rows = stmt.query_map(rusqlite::params![app_key], row_to_workspace)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        // Looked for outside the database's lock: a root on a disk that has
        // gone away can take its time to say so.
        let (present, gone): (Vec<_>, Vec<_>) = known
            .into_iter()
            .partition(|(_, workspace)| is_app(Path::new(&workspace.root)));
        if !gone.is_empty() {
            self.store.transaction(|tx| {
                for (_, workspace) in &gone {
                    tx.execute(
                        "DELETE FROM workspace WHERE root = ?1",
                        rusqlite::params![workspace.root],
                    )?;
                }
                Ok(())
            })?;
        }
        Ok(present)
    }

    /// Looks up each checkout whose repository has not been looked at, of
    /// one app or of every app, so that it is listed as it is now. Such a row
    /// may be under a root that is no longer the checkout's — one an older
    /// daemon recorded, or on Windows the `\\?\C:\...` migration 11 left
    /// — and looking it up is what moves it to the canonical one.
    fn settle(&self, app_key: Option<&str>) -> Result<(), StoreError> {
        let unsettled = self.store.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT root FROM workspace WHERE repo IS NULL AND (?1 IS NULL OR app_key = ?1)",
            )?;
            let rows = stmt.query_map(rusqlite::params![app_key], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        for recorded in unsettled {
            // One that is gone is dropped, as listing drops it, and not
            // looked for again by every lookup.
            if !is_app(Path::new(&recorded)) {
                self.store.transaction(|tx| {
                    tx.execute(
                        "DELETE FROM workspace WHERE root = ?1 AND repo IS NULL",
                        rusqlite::params![recorded],
                    )?;
                    Ok(())
                })?;
                continue;
            }
            // Not one to register when the database failed.
            let Some(identity) = self.registered(Path::new(&recorded)) else {
                continue;
            };
            // Still there, the row was not moved: the canonical root had one
            // already, settled, and that is the one kept.
            if identity.app_root.to_string_lossy() != recorded {
                self.store.transaction(|tx| {
                    tx.execute(
                        "DELETE FROM workspace WHERE root = ?1 AND repo IS NULL",
                        rusqlite::params![recorded],
                    )?;
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    fn resolve(&self, root: &Path, manifest: &Manifest) -> Result<Found, StoreError> {
        let cloud = cloud_id(manifest);
        let at = root.to_string_lossy();

        // Nearly always: it has been seen, and is what it was.
        let settled = self.store.query(|conn| {
            Ok(workspace_at(conn, &at)?.and_then(|known| {
                let unchanged = cloud.is_none() || known.cloud_id.as_deref() == cloud;
                // A row an older daemon left has not had its repository
                // looked at; it is settled once it has.
                (unchanged && known.repo.is_some()).then_some(Found {
                    key: known.app_key,
                    cloud_id: known.cloud_id,
                    workspace: known.name,
                })
            }))
        })?;
        if let Some(found) = settled {
            return Ok(found);
        }

        // New, or changed. Version control and the breadcrumb are read before
        // the database is locked: one of them is a process to run.
        let checkout = namespace::checkout(root);
        let crumb = Breadcrumb::read(root).filter(|crumb| crumb.is_for(root));
        // Any other is moved to the root, or dropped, when it is settled.
        let recorded = self.recorded_elsewhere(root)?.into_iter().next();
        let (found, notice) = self.store.transaction(|tx| {
            if let Some(recorded) = &recorded {
                // One row for the one place: recorded under both, the
                // canonical root's is the one kept.
                let sql = match workspace_at(tx, &at)? {
                    Some(_) => "DELETE FROM workspace WHERE ?1 IS NOT NULL AND root = ?2",
                    None => "UPDATE workspace SET root = ?1 WHERE root = ?2",
                };
                tx.execute(sql, rusqlite::params![at, recorded])?;
            }
            register(tx, root, cloud, &checkout, crumb.as_ref())
        })?;

        Breadcrumb {
            key: found.key.clone(),
            workspace: found.workspace.clone(),
            root: at.into_owned(),
        }
        .leave(root);
        if let Some(notice) = notice {
            self.notices
                .lock()
                .expect("app registry notices poisoned")
                .insert(root.to_path_buf(), notice);
        }
        Ok(found)
    }

    /// The roots an older daemon recorded this checkout under that are not
    /// the canonical one: it recorded whatever path a command was run from,
    /// which for an app reached through a symlink is another path to the same
    /// place.
    fn recorded_elsewhere(&self, root: &Path) -> Result<Vec<String>, StoreError> {
        let unvisited = self.store.query(|conn| {
            let mut stmt = conn.prepare("SELECT root FROM workspace WHERE repo IS NULL")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let at = root.to_string_lossy();
        Ok(unvisited
            .into_iter()
            .filter(|recorded| {
                *recorded != at
                    && encore_lib::paths::canonicalize(recorded).is_ok_and(|path| path == root)
            })
            .collect())
    }
}

/// What the registry says a checkout is.
struct Found {
    key: String,
    cloud_id: Option<String>,
    workspace: String,
}

/// A checkout's row, with its app's Encore Cloud id.
struct Known {
    app_key: String,
    name: String,
    /// `None` when an older daemon recorded the row: see the migration.
    repo: Option<String>,
    cloud_id: Option<String>,
}

fn workspace_at(conn: &Connection, root: &str) -> Result<Option<Known>, StoreError> {
    opt(conn.query_row(
        "SELECT w.app_key, w.name, w.repo, a.cloud_id FROM workspace w \
         JOIN app_registry a ON a.key = w.app_key WHERE w.root = ?1",
        rusqlite::params![root],
        |r| {
            Ok(Known {
                app_key: r.get(0)?,
                name: r.get(1)?,
                repo: r.get(2)?,
                cloud_id: r.get(3)?,
            })
        },
    ))
}

const SELECT_WORKSPACE: &str = "SELECT a.cloud_id, w.app_key, w.name, w.root, w.vcs, w.last_seen_at FROM workspace w \
     JOIN app_registry a ON a.key = w.app_key";

/// A row of [`SELECT_WORKSPACE`].
fn row_to_workspace(r: &rusqlite::Row<'_>) -> rusqlite::Result<(Option<String>, WorkspaceEntry)> {
    let cloud_id: Option<String> = r.get(0)?;
    let app_key: String = r.get(1)?;
    Ok((
        cloud_id.clone(),
        WorkspaceEntry {
            app_id: cloud_id.unwrap_or_else(|| app_key.clone()),
            app_key,
            name: r.get(2)?,
            root: r.get(3)?,
            vcs: r.get(4)?,
            last_seen_at: r.get(5)?,
        },
    ))
}

/// Works out which app the checkout at `root` is and records it, returning
/// that and anything the developer should be told. See the module docs for
/// the rules; `crumb` is the checkout's breadcrumb if it has one that is its
/// own.
fn register(
    tx: &Connection,
    root: &Path,
    cloud: Option<&str>,
    checkout: &Checkout,
    crumb: Option<&Breadcrumb>,
) -> Result<(Found, Option<String>), StoreError> {
    let at = root.to_string_lossy();
    let existing = workspace_at(tx, &at)?;
    let mut notice = None;

    let key = match (&existing, cloud) {
        // Known, and not linked: it is where it was. That is so for a
        // checkout of a linked app too. A commit from before the app was
        // linked has no id in its `encore.app.json`, and checking one out should
        // not take the app's databases away.
        (Some(known), None) => known.app_key.clone(),
        (Some(known), Some(cloud)) if known.cloud_id.as_deref() == Some(cloud) => {
            known.app_key.clone()
        }
        // Known, and its `encore.app.json` now names an app its own is not.
        (Some(known), Some(cloud)) => match linked_app(tx, cloud)? {
            Some(key) => {
                if key != known.app_key {
                    notice = Some(Notice::Joined {
                        cloud,
                        left: &known.app_key,
                    });
                }
                key
            }
            // Its app has just been linked: the same app, under a new id.
            None if known.cloud_id.is_none() => {
                link(tx, &known.app_key, cloud)?;
                known.app_key.clone()
            }
            // Its app is linked to another. An app's Encore Cloud id is which
            // app it is, so this is a different one.
            None => {
                notice = Some(Notice::Relinked {
                    cloud,
                    left: &known.app_key,
                });
                create_app(tx, cloud, Some(cloud))?
            }
        },
        (None, Some(cloud)) => match linked_app(tx, cloud)? {
            Some(key) => key,
            // The first checkout seen of the linked app. If it was known
            // before it was linked — by another worktree of the repository,
            // say — that app is the one that has been linked.
            None => match own_app(tx, crumb, checkout)? {
                Some((key, None)) => {
                    link(tx, &key, cloud)?;
                    key
                }
                _ => create_app(tx, cloud, Some(cloud))?,
            },
        },
        (None, None) => match own_app(tx, crumb, checkout)? {
            Some((key, _)) => key,
            None => create_app(tx, &namespace::app_dir_name(root), None)?,
        },
    };

    // The row the breadcrumb was left for, when the directory has moved.
    if let Some(crumb) = crumb.filter(|crumb| crumb.key == key && crumb.root != at) {
        tx.execute(
            "DELETE FROM workspace WHERE root = ?1 AND app_key = ?2",
            rusqlite::params![crumb.root, key],
        )?;
    }

    let name = match &existing {
        Some(known) if known.app_key == key => known.name.clone(),
        _ => {
            // In order: the name it had, the name version control gives it,
            // the name of its directory.
            let mut wanted = Vec::new();
            wanted.extend(existing.as_ref().map(|known| known.name.clone()));
            wanted.extend(
                crumb
                    .filter(|crumb| crumb.key == key)
                    .map(|crumb| crumb.workspace.clone()),
            );
            wanted.push(checkout.worktree.name.clone());
            wanted.push(namespace::app_dir_name(
                checkout.top.as_deref().unwrap_or(root),
            ));
            free_name(tx, &key, &at, &wanted)?
        }
    };

    // A checkout it had a row for keeps the time it was last used at: being
    // looked up — to be listed, say — is not being used, and only `track`
    // notes that.
    tx.execute(
        "INSERT INTO workspace (root, app_key, name, vcs, repo, created_at, last_seen_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, datetime('now'), datetime('now')) \
         ON CONFLICT (root) DO UPDATE SET \
             app_key = excluded.app_key, name = excluded.name, vcs = excluded.vcs, \
             repo = excluded.repo",
        rusqlite::params![
            at,
            key,
            name,
            checkout.worktree.vcs.as_str(),
            // Looked at, and not under version control: '' rather than NULL.
            checkout.repo.as_deref().unwrap_or(""),
        ],
    )?;

    let cloud_id: Option<String> = tx.query_row(
        "SELECT cloud_id FROM app_registry WHERE key = ?1",
        rusqlite::params![key],
        |r| r.get(0),
    )?;
    let notice = notice.map(|notice| notice.text(&name));
    Ok((
        Found {
            key,
            cloud_id,
            workspace: name,
        },
        notice,
    ))
}

/// The key of the app linked to `cloud`, if the registry has it.
///
/// An app an older daemon recorded is not known to be linked until it is next
/// seen, but its key says so: that daemon keyed a linked app by its Encore
/// Cloud id. It is taken for the app here, so that another checkout of it
/// seen first joins it rather than founding a second.
fn linked_app(tx: &Connection, cloud: &str) -> Result<Option<String>, StoreError> {
    let found: Option<(String, Option<String>)> = opt(tx.query_row(
        "SELECT key, cloud_id FROM app_registry \
         WHERE cloud_id = ?1 OR (cloud_id IS NULL AND key = ?1) \
         ORDER BY cloud_id IS NULL LIMIT 1",
        rusqlite::params![cloud],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ))?;
    let Some((key, cloud_id)) = found else {
        return Ok(None);
    };
    if cloud_id.is_none() {
        link(tx, &key, cloud)?;
    }
    Ok(Some(key))
}

/// Records that the app with key `key` is linked to `cloud`.
fn link(tx: &Connection, key: &str, cloud: &str) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE app_registry SET cloud_id = ?2 WHERE key = ?1",
        rusqlite::params![key, cloud],
    )?;
    Ok(())
}

/// The app a checkout the registry has no row for belongs to on its own
/// account — by its breadcrumb, else by its repository — with that app's
/// Encore Cloud id.
fn own_app(
    tx: &Connection,
    crumb: Option<&Breadcrumb>,
    checkout: &Checkout,
) -> Result<Option<(String, Option<String>)>, StoreError> {
    if let Some(crumb) = crumb {
        let cloud_id: Option<Option<String>> = opt(tx.query_row(
            "SELECT cloud_id FROM app_registry WHERE key = ?1",
            rusqlite::params![crumb.key],
            |r| r.get(0),
        ))?;
        return Ok(Some(match cloud_id {
            Some(cloud_id) => (crumb.key.clone(), cloud_id),
            // The breadcrumb outlived the database. The app's data is still
            // under the key it names, so the app is given that key again.
            None => {
                insert_app(tx, &crumb.key, None)?;
                (crumb.key.clone(), None)
            }
        }));
    }
    let Some(repo) = checkout.repo.as_deref() else {
        return Ok(None);
    };
    opt(tx.query_row(
        "SELECT a.key, a.cloud_id FROM workspace w JOIN app_registry a ON a.key = w.app_key \
         WHERE w.repo = ?1 ORDER BY w.last_seen_at DESC LIMIT 1",
        rusqlite::params![repo],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ))
}

/// Registers a new app, keyed by `wanted` or, if another app has that for its
/// key or its id, by `wanted` with a number after it. Returns the key.
fn create_app(tx: &Connection, wanted: &str, cloud: Option<&str>) -> Result<String, StoreError> {
    let mut key = wanted.to_string();
    let mut n = 1;
    loop {
        let taken: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM app_registry WHERE key = ?1 OR cloud_id = ?1)",
            rusqlite::params![key],
            |r| r.get(0),
        )?;
        if !taken {
            break;
        }
        n += 1;
        key = format!("{wanted}-{n}");
    }
    insert_app(tx, &key, cloud)?;
    Ok(key)
}

fn insert_app(tx: &Connection, key: &str, cloud: Option<&str>) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO app_registry (key, cloud_id, created_at) VALUES (?1, ?2, datetime('now'))",
        rusqlite::params![key, cloud],
    )?;
    Ok(())
}

/// The first of `wanted` that no other checkout of the app has for its name,
/// or the last of them with a number after it.
///
/// A name held by a checkout that is no longer there is free: the row is
/// dropped, as [`AppRegistry::list`] would have dropped it.
fn free_name(
    tx: &Connection,
    app_key: &str,
    root: &str,
    wanted: &[String],
) -> Result<String, StoreError> {
    let last = wanted.last().expect("a name is always wanted");
    let numbered = (2..).map(|n| format!("{last}-{n}"));
    for name in wanted.iter().cloned().chain(numbered) {
        let holder: Option<String> = opt(tx.query_row(
            "SELECT root FROM workspace WHERE app_key = ?1 AND name = ?2",
            rusqlite::params![app_key, name],
            |r| r.get(0),
        ))?;
        match holder {
            None => return Ok(name),
            Some(holder) if holder == root => return Ok(name),
            Some(holder) if !is_app(Path::new(&holder)) => {
                tx.execute(
                    "DELETE FROM workspace WHERE root = ?1",
                    rusqlite::params![holder],
                )?;
                return Ok(name);
            }
            Some(_) => {}
        }
    }
    unreachable!("the numbered names do not run out")
}

/// What to tell the developer when a checkout stops being the app it was.
enum Notice<'a> {
    /// It is linked to an app the registry already had.
    Joined { cloud: &'a str, left: &'a str },
    /// It is linked to another app than it was.
    Relinked { cloud: &'a str, left: &'a str },
}

impl Notice<'_> {
    fn text(&self, workspace: &str) -> String {
        match self {
            Notice::Joined { cloud, left } => format!(
                "this checkout is linked to {cloud}, an app already on this machine: \
                 it is now that app's workspace {workspace:?}. \
                 The local data it had as {left:?} is kept but no longer used"
            ),
            Notice::Relinked { cloud, left } => format!(
                "this checkout is now linked to {cloud}: a different app, with local data of its own. \
                 The local data it had as {left:?} is kept but no longer used"
            ),
        }
    }
}

/// The file a checkout is known by once its directory has moved.
///
/// Under `.encore/`, and in a file of its own: `.encore/workspace` is the
/// developer's, and an older binary refuses a key in it that it does not
/// know. Beside it goes a `.gitignore` that ignores the whole directory, so
/// that the breadcrumb is never committed whatever the checkout's own ignore
/// rules say. A committed one would travel to other machines with the
/// repository, and a clone there that believed it would take this machine's
/// key, and with it the local data of any app there under that key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Breadcrumb {
    /// The storage key of the checkout's app.
    key: String,
    /// The checkout's name within the app.
    workspace: String,
    /// The root the breadcrumb was left at.
    root: String,
}

impl Breadcrumb {
    const RELATIVE_PATH: &'static str = ".encore/identity";

    /// What keeps `.encore/` out of Git, and out of anything else that reads
    /// `.gitignore` files (jj does).
    const IGNORE_PATH: &'static str = ".encore/.gitignore";

    const IGNORE: &'static str = "\
# Written by Encore: what is in .encore/ is this checkout's, on this machine,
# and not for committing — but for migration/, the record of `encore migrate`,
# which is for the team.
*
!migration/
!migration/**
";

    /// What [`IGNORE`](Self::IGNORE) was before there was a migration record
    /// to commit: a file that says exactly this is Encore's, and is brought
    /// up to date.
    const IGNORE_BEFORE_MIGRATIONS: &'static str = "\
# Written by Encore: nothing in .encore/ is for committing. What is here is
# this checkout's, on this machine.
*
";

    const HEADER: &'static str = "\
# Written by Encore, so that this checkout is still recognised once its
# directory has been moved or renamed. It says which app on this machine the
# checkout is; it means nothing on another, and is not for committing.
";

    fn of(identity: &Identity) -> Self {
        Self {
            key: identity.key.clone(),
            workspace: identity.workspace.clone(),
            root: identity.app_root.to_string_lossy().into_owned(),
        }
    }

    /// The breadcrumb in the checkout at `root`, if there is one to be read.
    fn read(root: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(root.join(Self::RELATIVE_PATH)).ok()?;
        toml_edit::de::from_str(&text).ok()
    }

    /// Whether the breadcrumb is the checkout at `root`'s own: left there, or
    /// left somewhere that is no longer an app, which is what moving a
    /// directory does. One left at a root that is still an app came along in
    /// a copy, and the copy is not the app the original is. Left at another
    /// spelling of `root` — on Windows, the `\\?\C:\...` an older daemon
    /// canonicalized to — it was left there too.
    fn is_for(&self, root: &Path) -> bool {
        let left_at = Path::new(&self.root);
        left_at == root || !is_app(left_at) || canonical(left_at) == root
    }

    /// Leaves the breadcrumb at `root`, unless it is there already, with the
    /// `.gitignore` that keeps it out of Git. Not being able to costs only
    /// what the breadcrumb is for: a checkout that cannot be written to is
    /// still an app.
    fn leave(&self, root: &Path) {
        let path = root.join(Self::RELATIVE_PATH);
        let written = Self::ignore(root).and_then(|()| {
            if Self::read(root).as_ref() == Some(self) {
                return Ok(());
            }
            let body = toml_edit::ser::to_string(self).map_err(std::io::Error::other)?;
            std::fs::write(&path, format!("{}{body}", Self::HEADER))
        });
        if let Err(err) = written {
            tracing::debug!(error = %err, path = %path.display(), "could not leave the app's breadcrumb");
        }
    }

    /// Puts the `.gitignore` in the checkout at `root`'s `.encore/`, first,
    /// so the breadcrumb is never there without it. One that is there
    /// already is the developer's to keep, and left as it is — unless it is
    /// Encore's own from before the migration record, which is brought up to
    /// date. Also done for a breadcrumb left before there was one.
    fn ignore(root: &Path) -> std::io::Result<()> {
        let path = root.join(Self::IGNORE_PATH);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        if std::fs::read_to_string(&path).is_ok_and(|text| text == Self::IGNORE_BEFORE_MIGRATIONS) {
            return std::fs::write(&path, Self::IGNORE);
        }
        let created = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path);
        match created {
            Ok(mut file) => std::io::Write::write_all(&mut file, Self::IGNORE.as_bytes()),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(err) => Err(err),
        }
    }
}

/// Whether `root` is the root of an app, or of an Encore v1 app to upgrade.
fn is_app(root: &Path) -> bool {
    encore_lib::paths::is_app_root(root) || is_v1_app(root)
}

/// Whether `root` is an Encore v1 app's root, which `encore migrate` upgrades:
/// it holds an `encore.app` and requires Encore v1's SDK, or has an upgrade
/// under way.
fn is_v1_app(root: &Path) -> bool {
    root.join(AppManifest::LEGACY_RELATIVE_PATH).is_file() && crate::v1::is_v1_upgrade_root(root)
}

/// Runs `f`, which waits on the disk or on version control, without holding
/// up the async tasks of the runtime worker it is called on: they are handed
/// to another worker meanwhile. Anywhere else it simply runs `f`.
fn blocking<T>(f: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

fn canonical(path: &Path) -> PathBuf {
    encore_lib::paths::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The app's manifest, or the default one for an app whose manifest cannot be
/// read: that is an app with no id and no namespace of its choosing.
fn load_manifest(app_root: &Path) -> Manifest {
    let loaded = match app_root.join(AppManifest::RELATIVE_PATH).is_file() || !is_v1_app(app_root) {
        true => Manifest::load(app_root),
        // An Encore v1 app's id is in its `encore.app`.
        false => AppManifest::load_file(&app_root.join(AppManifest::LEGACY_RELATIVE_PATH))
            .and_then(|app| {
                Ok(Manifest {
                    app,
                    workspace: WorkspaceManifest::load(app_root)?.unwrap_or_default(),
                })
            }),
    };
    loaded.unwrap_or_else(|err| {
        tracing::warn!(error = %err, "failed to load app manifest; using defaults");
        Manifest::default()
    })
}

/// The Encore Cloud app the manifest links to, if it links to one.
fn cloud_id(manifest: &Manifest) -> Option<&str> {
    Some(manifest.app.app_id.as_str()).filter(|id| !id.is_empty())
}

/// The infra namespace of a checkout named `workspace`: the one
/// `.encore/workspace` sets, else the name.
fn infra_namespace(manifest: &Manifest, workspace: &str) -> String {
    manifest
        .workspace
        .infra_namespace
        .as_deref()
        .filter(|ns| !ns.is_empty())
        .unwrap_or(workspace)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine's worth of apps: a registry, and a directory to put apps in.
    struct Machine {
        registry: AppRegistry,
        store: Arc<DaemonStore>,
        dir: tempfile::TempDir,
    }

    impl Machine {
        async fn new() -> Self {
            let store = Arc::new(DaemonStore::in_memory().await.unwrap());
            Self {
                registry: AppRegistry::new(store.clone()),
                store,
                dir: tempfile::tempdir().unwrap(),
            }
        }

        /// The canonical path of `relative`, `/`-separated, under the
        /// machine's directory. Joined a component at a time, so it is spelled
        /// as the registry spells a canonical root: on Windows a `/` joined in
        /// whole would be kept as written.
        fn path(&self, relative: &str) -> PathBuf {
            relative
                .split('/')
                .fold(canonical(self.dir.path()), |path, part| path.join(part))
        }

        /// Makes an app at `relative`, linked to `cloud` if given.
        fn app(&self, relative: &str, cloud: Option<&str>) -> PathBuf {
            let root = self.path(relative);
            std::fs::create_dir_all(&root).unwrap();
            write_manifest(&root, cloud);
            root
        }

        fn identify(&self, root: &Path) -> Identity {
            self.registry.identify(root)
        }

        /// The roots of the workspaces the registry lists, by app key.
        fn listed(&self) -> Vec<(String, Vec<String>)> {
            self.registry
                .list()
                .unwrap()
                .into_iter()
                .map(|app| {
                    let names = app.workspaces.into_iter().map(|w| w.name).collect();
                    (app.key, names)
                })
                .collect()
        }

        /// Records an app and a checkout of it the way a daemon from before
        /// the registry did: keyed by the id it worked out, with nothing
        /// known of the repository.
        fn recorded_by_an_older_daemon(&self, app_id: &str, name: &str, root: &Path) {
            self.store
                .transaction(|tx| {
                    tx.execute(
                        "INSERT OR IGNORE INTO app_registry (key, cloud_id, created_at) \
                         VALUES (?1, NULL, datetime('now'))",
                        rusqlite::params![app_id],
                    )?;
                    tx.execute(
                        "INSERT INTO workspace (root, app_key, name, vcs, repo, created_at, last_seen_at) \
                         VALUES (?1, ?2, ?3, 'none', NULL, datetime('now'), datetime('now'))",
                        rusqlite::params![root.to_string_lossy(), app_id, name],
                    )?;
                    Ok(())
                })
                .unwrap();
        }
    }

    fn write_manifest(root: &Path, cloud: Option<&str>) {
        let text = match cloud {
            Some(cloud) => format!("{{\"id\": \"{cloud}\"}}\n"),
            None => "{}\n".to_string(),
        };
        std::fs::write(root.join("encore.app.json"), text).unwrap();
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@encore.dev"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A git repository at `root` with everything in it committed.
    /// The files Git would add in the repository at `dir`, but has not.
    fn untracked(dir: &Path) -> Vec<String> {
        git_lines(dir, &["ls-files", "--others", "--exclude-standard"])
    }

    /// The files Git has in its index in the repository at `dir`.
    fn tracked(dir: &Path) -> Vec<String> {
        git_lines(dir, &["ls-files"])
    }

    fn git_lines(dir: &Path, args: &[&str]) -> Vec<String> {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn committed(root: &Path) {
        git(root, &["init", "--quiet"]);
        git(root, &["add", "--all"]);
        git(root, &["commit", "--quiet", "--message", "commit"]);
    }

    #[tokio::test]
    async fn an_unlinked_app_is_keyed_by_its_directorys_name() {
        let m = Machine::new().await;
        let shop = m.app("src/shop", None);

        let identity = m.identify(&shop);
        assert_eq!(identity.key, "shop");
        assert_eq!(identity.cloud_id, None);
        assert_eq!(identity.app_id(), "shop");
        assert_eq!(identity.workspace, "default");
        assert_eq!(identity.namespace, "default");
        assert_eq!(identity.app_ref(), "shop");
        assert_eq!(identity.app_root, shop);
        // What a process with no registry would have said: nothing moves for
        // an app that shares its name with no other.
        assert_eq!(identity, Identity::derived(&shop));
        // And it is the same the next time.
        assert_eq!(m.identify(&shop), identity);
        assert_eq!(
            m.listed(),
            [("shop".to_string(), vec!["default".to_string()])]
        );
    }

    #[tokio::test]
    async fn a_linked_app_is_keyed_by_its_cloud_id() {
        let m = Machine::new().await;
        let shop = m.app("src/shop", Some("shop-ab12"));

        let identity = m.identify(&shop);
        assert_eq!(identity.key, "shop-ab12");
        assert_eq!(identity.cloud_id.as_deref(), Some("shop-ab12"));
        assert_eq!(identity.app_id(), "shop-ab12");
        assert_eq!(identity, Identity::derived(&shop));
    }

    #[tokio::test]
    async fn two_unlinked_apps_in_directories_of_one_name_are_two_apps() {
        let m = Machine::new().await;
        let one = m.app("one/backend", None);
        let two = m.app("two/backend", None);

        let (one, two) = (m.identify(&one), m.identify(&two));
        assert_eq!(one.key, "backend");
        assert_eq!(two.key, "backend-2");
        // Which is the point: they no longer share a database.
        assert_ne!(one.cluster(ClusterType::Run), two.cluster(ClusterType::Run));
    }

    #[tokio::test]
    async fn linking_an_app_changes_its_id_and_nothing_else() {
        let m = Machine::new().await;
        let shop = m.app("src/shop", None);
        let before = m.identify(&shop);

        write_manifest(&shop, Some("shop-ab12"));
        let after = m.identify(&shop);
        assert_eq!(after.app_id(), "shop-ab12");
        assert_eq!(after.key, "shop");
        // Its data is where it was.
        assert_eq!(
            after.cluster(ClusterType::Run),
            before.cluster(ClusterType::Run)
        );
        assert_eq!(m.registry.take_notice(&shop), None);

        // A reference from before it was linked still finds it, as one by its
        // new id does.
        for id in ["shop", "shop-ab12"] {
            let found = m.registry.find(id, "default").unwrap().unwrap();
            assert_eq!(found.root, shop.to_string_lossy());
            assert_eq!(found.app_id, "shop-ab12");
        }
        assert_eq!(m.registry.find("shop", "feature").unwrap(), None);
        assert_eq!(m.registry.find("nope", "default").unwrap(), None);
    }

    #[tokio::test]
    async fn every_checkout_linked_to_one_cloud_app_is_that_app() {
        let m = Machine::new().await;
        let first = m.app("work/shop", Some("shop-ab12"));
        let second = m.app("review/shop-review", Some("shop-ab12"));
        let third = m.app("other/shop-review", Some("shop-ab12"));

        let first = m.identify(&first);
        let second = m.identify(&second);
        let third = m.identify(&third);
        assert_eq!(first.key, "shop-ab12");
        assert_eq!(second.key, "shop-ab12");
        assert_eq!(third.key, "shop-ab12");
        // The first seen is the app's main checkout. A later one is named for
        // its directory, and so has databases of its own, as a worktree has.
        assert_eq!(first.workspace, "default");
        assert_eq!(second.workspace, "shop-review");
        assert_eq!(third.workspace, "shop-review-2");
        assert_eq!(second.namespace, "shop-review");
        assert_eq!(second.app_ref(), "shop-ab12#shop-review");
        assert_ne!(
            first.cluster(ClusterType::Run),
            second.cluster(ClusterType::Run)
        );
        // Joining an app with nothing left behind is nothing to remark on.
        assert_eq!(m.registry.take_notice(&second.app_root), None);
    }

    #[tokio::test]
    async fn two_apps_linked_to_one_cloud_app_become_one_and_say_so() {
        let m = Machine::new().await;
        let shop = m.app("one/shop", None);
        let store = m.app("two/store", None);
        assert_eq!(m.identify(&shop).key, "shop");
        assert_eq!(m.identify(&store).key, "store");

        write_manifest(&shop, Some("shop-ab12"));
        assert_eq!(m.identify(&shop).key, "shop");
        write_manifest(&store, Some("shop-ab12"));
        let joined = m.identify(&store);
        // The second to be linked joins the first.
        assert_eq!(joined.key, "shop");
        assert_eq!(joined.workspace, "store");

        let notice = m.registry.take_notice(&store).expect("it is said");
        assert!(notice.contains("shop-ab12"), "{notice}");
        assert!(notice.contains("\"store\""), "{notice}");
        // Once.
        assert_eq!(m.registry.take_notice(&store), None);
        assert_eq!(m.identify(&store), joined);
        assert_eq!(m.registry.take_notice(&store), None);
    }

    #[tokio::test]
    async fn an_app_linked_to_another_cloud_app_is_another_app() {
        let m = Machine::new().await;
        let shop = m.app("src/shop", Some("shop-ab12"));
        assert_eq!(m.identify(&shop).key, "shop-ab12");

        write_manifest(&shop, Some("shop-cd34"));
        let relinked = m.identify(&shop);
        assert_eq!(relinked.key, "shop-cd34");
        assert_eq!(relinked.workspace, "default");
        let notice = m.registry.take_notice(&shop).expect("it is said");
        assert!(notice.contains("shop-cd34"), "{notice}");
        assert!(notice.contains("\"shop-ab12\""), "{notice}");
    }

    #[tokio::test]
    async fn a_checkout_from_before_the_app_was_linked_is_still_the_app() {
        let m = Machine::new().await;
        let shop = m.app("src/shop", Some("shop-ab12"));
        let linked = m.identify(&shop);

        // An older commit, checked out: its `encore.app.json` has no id.
        write_manifest(&shop, None);
        assert_eq!(m.identify(&shop), linked);
    }

    #[tokio::test]
    async fn a_directory_that_moved_is_the_app_it_was() {
        let m = Machine::new().await;
        let shop = m.app("src/shop", None);
        let before = m.registry.track(&shop);

        let moved = m.path("elsewhere/store");
        std::fs::create_dir_all(moved.parent().unwrap()).unwrap();
        std::fs::rename(&shop, &moved).unwrap();

        let after = m.identify(&moved);
        assert_eq!(after.key, "shop");
        assert_eq!(after.workspace, "default");
        assert_eq!(
            after.cluster(ClusterType::Run),
            before.cluster(ClusterType::Run)
        );
        // One checkout, not two: the entry moved with it.
        let listed = m.registry.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].workspaces.len(), 1);
        assert_eq!(listed[0].workspaces[0].root, moved.to_string_lossy());
        // And the breadcrumb says where it is now.
        assert_eq!(
            Breadcrumb::read(&moved).unwrap().root,
            moved.to_string_lossy()
        );
    }

    #[tokio::test]
    async fn a_copy_of_a_directory_is_an_app_of_its_own() {
        let m = Machine::new().await;
        let shop = m.app("src/shop", None);
        m.registry.track(&shop);

        // `cp -r`: the breadcrumb comes along.
        let copy = m.app("src/shop-copy", None);
        std::fs::create_dir_all(copy.join(".encore")).unwrap();
        std::fs::copy(
            shop.join(Breadcrumb::RELATIVE_PATH),
            copy.join(Breadcrumb::RELATIVE_PATH),
        )
        .unwrap();

        assert_eq!(m.identify(&copy).key, "shop-copy");
        assert_eq!(m.identify(&shop).key, "shop");
        assert_eq!(Breadcrumb::read(&copy).unwrap().key, "shop-copy");
    }

    #[tokio::test]
    async fn a_worktree_of_an_unlinked_app_is_a_workspace_of_it() {
        let m = Machine::new().await;
        let repo = m.path("repo");
        let shop = m.app("repo/apps/shop", None);
        let blog = m.app("repo/apps/blog", None);
        committed(&repo);
        let feature = m.path("feature");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "feature",
                feature.to_str().unwrap(),
            ],
        );

        let main = m.identify(&shop);
        let worktree = m.identify(&feature.join("apps/shop"));
        assert_eq!(main.key, "shop");
        assert_eq!(worktree.key, "shop");
        assert_eq!(main.workspace, "default");
        assert_eq!(worktree.workspace, "feature");
        assert_eq!(worktree.namespace, "feature");
        // Another app in the same repository is another app, in either
        // checkout.
        assert_eq!(m.identify(&feature.join("apps/blog")).key, "blog");
        assert_eq!(m.identify(&blog).key, "blog");

        // Linked from the worktree, it is the app that is linked: the main
        // checkout is one of the linked app, by the same key.
        write_manifest(&feature.join("apps/shop"), Some("shop-ab12"));
        let linked = m.identify(&feature.join("apps/shop"));
        assert_eq!(linked.key, "shop");
        assert_eq!(linked.app_id(), "shop-ab12");
        assert_eq!(m.identify(&shop).app_id(), "shop-ab12");
    }

    #[tokio::test]
    async fn a_worktree_seen_first_after_the_app_was_linked_is_that_app() {
        let m = Machine::new().await;
        let repo = m.path("shop");
        let shop = m.app("shop", None);
        // Run before its directory was a repository, and once since.
        assert_eq!(m.registry.track(&shop).key, "shop");
        // Its own ignore rules leave `.encore/` alone: the breadcrumb is
        // still not committed.
        committed(&repo);
        assert!(!tracked(&repo).iter().any(|file| file.contains(".encore")));
        assert_eq!(m.registry.track(&shop).key, "shop");

        // Linked and committed, and then run from a new worktree before it
        // is run from here again.
        write_manifest(&shop, Some("shop-ab12"));
        git(&repo, &["commit", "--quiet", "--all", "--message", "link"]);
        let feature = m.path("shop-feature");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "feature",
                feature.to_str().unwrap(),
            ],
        );

        let worktree = m.identify(&feature);
        assert_eq!(worktree.key, "shop");
        assert_eq!(worktree.app_id(), "shop-ab12");
        // Git names a worktree for its directory.
        assert_eq!(worktree.workspace, "shop-feature");
    }

    #[tokio::test]
    async fn two_clones_of_an_unlinked_app_are_two_apps() {
        let m = Machine::new().await;
        let one = m.app("one/shop", None);
        committed(&one);
        let two = m.path("two/shop");
        std::fs::create_dir_all(two.parent().unwrap()).unwrap();
        git(&one, &["clone", "--quiet", ".", two.to_str().unwrap()]);

        assert_eq!(m.identify(&one).key, "shop");
        assert_eq!(m.identify(&two).key, "shop-2");
    }

    #[tokio::test]
    async fn the_namespace_is_the_checkouts_to_set() {
        let m = Machine::new().await;
        let shop = m.app("src/shop", None);
        std::fs::create_dir_all(shop.join(".encore")).unwrap();
        std::fs::write(
            shop.join(".encore/workspace"),
            "infra_namespace = \"staging\"\n",
        )
        .unwrap();

        let identity = m.identify(&shop);
        assert_eq!(identity.workspace, "default");
        assert_eq!(identity.namespace, "staging");
        assert_eq!(identity.cluster(ClusterType::Run).namespace, "staging");
        // An empty one is none.
        std::fs::write(shop.join(".encore/workspace"), "infra_namespace = \"\"\n").unwrap();
        assert_eq!(m.identify(&shop).namespace, "default");
    }

    #[tokio::test]
    async fn what_is_not_an_app_is_not_registered() {
        let m = Machine::new().await;
        let dir = m.path("src/notes");
        std::fs::create_dir_all(&dir).unwrap();

        let identity = m.registry.track(&dir);
        assert_eq!(identity.key, "notes");
        assert!(m.registry.list().unwrap().is_empty());
        assert!(!dir.join(".encore").exists());

        // Nor is somewhere that is not there at all.
        let missing = m.path("src/missing");
        assert_eq!(m.registry.track(&missing).key, "missing");
        assert!(m.registry.list().unwrap().is_empty());
    }

    /// Makes an Encore v1 TypeScript app at `root`: an `encore.app` naming
    /// `cloud`, and a `package.json` requiring `encore.dev`.
    fn write_v1_app(root: &Path, cloud: &str) {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(
            root.join("encore.app"),
            format!("// v1\n{{\"id\": \"{cloud}\", \"lang\": \"typescript\"}}\n"),
        )
        .unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"dependencies": {"encore.dev": "^1.50.0"}}"#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn a_v1_app_is_registered_under_its_encore_app_id() {
        let m = Machine::new().await;
        let root = m.path("src/v1shop");
        write_v1_app(&root, "automativity");

        let identity = m.identify(&root);
        assert_eq!(identity.cloud_id.as_deref(), Some("automativity"));
        assert_eq!(identity.app_ref(), "automativity");
        let found = m.registry.find("automativity", "default").unwrap();
        assert_eq!(found.map(|w| w.root), Some(root.to_string_lossy().into()));
        // Listed, and not dropped as gone.
        assert_eq!(m.listed().len(), 1);
    }

    #[tokio::test]
    async fn a_v1_app_with_both_manifests_is_registered() {
        let m = Machine::new().await;
        let root = m.path("src/v1both");
        write_v1_app(&root, "automativity");
        write_manifest(&root, Some("automativity"));

        let identity = m.identify(&root);
        assert_eq!(identity.app_ref(), "automativity");
        let found = m.registry.find("automativity", "default").unwrap();
        assert_eq!(found.map(|w| w.root), Some(root.to_string_lossy().into()));
    }

    #[tokio::test]
    async fn an_encore_app_without_encore_v1_is_not_registered() {
        let m = Machine::new().await;
        let root = m.path("src/legacy");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("encore.app"), "{\"id\": \"legacy\"}").unwrap();

        m.identify(&root);
        assert!(m.registry.list().unwrap().is_empty());
    }

    #[tokio::test]
    async fn using_a_checkout_leaves_its_breadcrumb() {
        let m = Machine::new().await;
        let shop = m.app("src/shop", None);
        m.registry.track(&shop);

        let text = std::fs::read_to_string(shop.join(".encore/identity")).unwrap();
        assert!(text.starts_with("# Written by Encore"), "{text}");
        assert_eq!(
            Breadcrumb::read(&shop),
            Some(Breadcrumb {
                key: "shop".to_string(),
                workspace: "default".to_string(),
                root: shop.to_string_lossy().into_owned(),
            })
        );
        // One that was deleted is left again.
        std::fs::remove_dir_all(shop.join(".encore")).unwrap();
        m.registry.track(&shop);
        assert!(Breadcrumb::read(&shop).is_some());
    }

    #[tokio::test]
    async fn the_breadcrumb_is_never_committed() {
        let m = Machine::new().await;
        let shop = m.app("src/shop", None);
        git(&shop, &["init", "--quiet"]);
        m.registry.track(&shop);

        // Nothing under `.encore/` is anything Git would add, though the
        // checkout ignores nothing of its own.
        assert!(!shop.join(".gitignore").exists());
        assert_eq!(untracked(&shop), ["encore.app.json"]);
        git(&shop, &["add", "--all"]);
        assert_eq!(tracked(&shop), ["encore.app.json"]);

        // A breadcrumb left before there was a `.gitignore` gets one.
        std::fs::remove_file(shop.join(".encore/.gitignore")).unwrap();
        m.registry.track(&shop);
        assert_eq!(
            std::fs::read_to_string(shop.join(".encore/.gitignore")).unwrap(),
            Breadcrumb::IGNORE
        );

        // The migration record is the one thing in it that is committed.
        std::fs::create_dir_all(shop.join(".encore/migration/notes")).unwrap();
        std::fs::write(shop.join(".encore/migration/journal.jsonl"), "{}\n").unwrap();
        std::fs::write(shop.join(".encore/migration/notes/lead.md"), "notes\n").unwrap();
        assert_eq!(
            untracked(&shop),
            [
                ".encore/migration/journal.jsonl",
                ".encore/migration/notes/lead.md"
            ]
        );

        // Encore's own from before the record is brought up to date.
        std::fs::write(
            shop.join(".encore/.gitignore"),
            Breadcrumb::IGNORE_BEFORE_MIGRATIONS,
        )
        .unwrap();
        std::fs::remove_file(shop.join(".encore/identity")).unwrap();
        m.registry.track(&shop);
        assert_eq!(
            std::fs::read_to_string(shop.join(".encore/.gitignore")).unwrap(),
            Breadcrumb::IGNORE
        );

        // One the developer wrote is theirs.
        std::fs::write(shop.join(".encore/.gitignore"), "/identity\n").unwrap();
        std::fs::remove_file(shop.join(".encore/identity")).unwrap();
        m.registry.track(&shop);
        assert_eq!(
            std::fs::read_to_string(shop.join(".encore/.gitignore")).unwrap(),
            "/identity\n"
        );
        assert!(Breadcrumb::read(&shop).is_some());
    }

    #[tokio::test]
    async fn the_migration_record_is_committed_under_the_rules_init_writes() {
        let m = Machine::new().await;
        let shop = m.app("src/shop", None);
        git(&shop, &["init", "--quiet"]);
        crate::app::gitignore::ensure(&shop).unwrap();

        std::fs::create_dir_all(shop.join(".encore/cache")).unwrap();
        std::fs::write(shop.join(".encore/cache/build"), "x\n").unwrap();
        std::fs::create_dir_all(shop.join(".encore/migration/notes")).unwrap();
        std::fs::write(shop.join(".encore/migration/journal.jsonl"), "{}\n").unwrap();
        std::fs::write(shop.join(".encore/migration/notes/lead.md"), "notes\n").unwrap();
        let expected = [
            ".encore/migration/journal.jsonl",
            ".encore/migration/notes/lead.md",
            ".gitignore",
            "encore.app.json",
        ];

        // The root rules alone, before the daemon has written its own.
        assert_eq!(untracked(&shop), expected);

        m.registry.track(&shop);
        assert_eq!(untracked(&shop), expected);
    }

    #[tokio::test]
    async fn a_checkout_that_is_gone_is_dropped_and_comes_back_as_itself() {
        let m = Machine::new().await;
        let shop = m.app("src/shop", None);
        let blog = m.app("src/blog", None);
        m.registry.track(&shop);
        m.registry.track(&blog);

        // A drive that is not mounted.
        let away = m.path("away");
        std::fs::rename(&shop, &away).unwrap();
        assert_eq!(
            m.listed(),
            [("blog".to_string(), vec!["default".to_string()])]
        );

        std::fs::rename(&away, &shop).unwrap();
        let back = m.identify(&shop);
        assert_eq!(back.key, "shop");
        assert_eq!(back.workspace, "default");
        assert_eq!(m.listed().len(), 2);
    }

    #[tokio::test]
    async fn a_key_is_never_given_to_another_app() {
        let m = Machine::new().await;
        let shop = m.app("src/shop", None);
        m.registry.track(&shop);
        std::fs::remove_dir_all(&shop).unwrap();
        assert!(m.registry.list().unwrap().is_empty());

        // Its data is still under its key, and this is not that app.
        let unrelated = m.app("other/shop", None);
        assert_eq!(m.identify(&unrelated).key, "shop-2");
    }

    #[tokio::test]
    async fn forgetting_a_checkout_drops_its_entry_and_not_its_app() {
        let m = Machine::new().await;
        let shop = m.app("src/shop", None);
        let again = m.app("other/shop", None);
        m.registry.track(&shop);
        assert_eq!(m.registry.track(&again).key, "shop-2");

        assert!(m.registry.forget(&again).unwrap());
        assert!(!m.registry.forget(&again).unwrap());
        assert_eq!(
            m.listed(),
            [("shop".to_string(), vec!["default".to_string()])]
        );
        // Used again, it is the app it was.
        assert_eq!(m.identify(&again).key, "shop-2");
        assert_eq!(m.listed().len(), 2);
    }

    #[tokio::test]
    async fn a_name_held_by_a_checkout_that_is_gone_is_free() {
        let m = Machine::new().await;
        let first = m.app("one/shop", Some("shop-ab12"));
        assert_eq!(m.identify(&first).workspace, "default");
        std::fs::remove_dir_all(&first).unwrap();

        let second = m.app("two/shop", Some("shop-ab12"));
        let second = m.identify(&second);
        assert_eq!(second.key, "shop-ab12");
        assert_eq!(second.workspace, "default");
    }

    #[tokio::test]
    async fn the_apps_are_listed_most_recently_used_first() {
        let m = Machine::new().await;
        let shop = m.app("src/shop", Some("shop-ab12"));
        let review = m.app("src/shop-review", Some("shop-ab12"));
        let blog = m.app("src/blog", None);
        for root in [&shop, &review, &blog] {
            m.registry.track(root);
        }
        m.store
            .transaction(|tx| {
                tx.execute(
                    "UPDATE workspace SET last_seen_at = '2026-01-01 00:00:00' WHERE app_key = 'blog'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();

        let listed = m.registry.list().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].app_id(), "shop-ab12");
        assert_eq!(
            listed[0]
                .workspaces
                .iter()
                .map(|w| w.name.as_str())
                .collect::<Vec<_>>(),
            ["default", "shop-review"]
        );
        assert_eq!(listed[1].app_id(), "blog");
        // One app's, by its key.
        assert_eq!(m.registry.workspaces("shop-ab12").unwrap().len(), 2);
        assert!(m.registry.workspaces("nope").unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_app_an_older_daemon_recorded_keeps_its_key() {
        let m = Machine::new().await;
        let shop = m.app("one/shop", Some("shop-ab12"));
        let clone = m.app("two/shop-clone", Some("shop-ab12"));
        let notes = m.app("src/notes", None);
        m.recorded_by_an_older_daemon("shop-ab12", "default", &shop);
        m.recorded_by_an_older_daemon("notes", "feature", &notes);

        // Another checkout of the linked app, seen before the recorded one
        // is: it joins the recorded app rather than founding a second.
        let clone = m.identify(&clone);
        assert_eq!(clone.key, "shop-ab12");
        assert_eq!(clone.workspace, "shop-clone");

        let shop = m.identify(&shop);
        assert_eq!(shop.key, "shop-ab12");
        assert_eq!(shop.cloud_id.as_deref(), Some("shop-ab12"));
        assert_eq!(shop.workspace, "default");
        assert_eq!(m.registry.take_notice(&shop.app_root), None);

        // A recorded checkout keeps the name it was recorded under.
        let notes = m.identify(&notes);
        assert_eq!(notes.key, "notes");
        assert_eq!(notes.workspace, "feature");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_older_daemons_record_under_another_path_to_the_app_is_found() {
        let m = Machine::new().await;
        let shop = m.app("real/shop", None);
        let link = m.path("current");
        std::os::unix::fs::symlink(&shop, &link).unwrap();
        // It keyed the app by the name of the path it was given.
        m.recorded_by_an_older_daemon("current", "default", &link);

        let identity = m.identify(&link);
        assert_eq!(identity.key, "current");
        assert_eq!(identity.app_root, shop);
        // Reached by its real path it is the same checkout.
        assert_eq!(m.identify(&shop), identity);
        let listed = m.registry.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].workspaces.len(), 1);
        assert_eq!(listed[0].workspaces[0].root, shop.to_string_lossy());
    }

    /// As beta.9 on Windows left a checkout: its breadcrumb holds another
    /// spelling of its root (there `\\?\C:\...`), and so does its row, with
    /// its repository looked at.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_breadcrumb_left_under_another_spelling_of_the_root_is_its_own() {
        let m = Machine::new().await;
        let shop = m.app("real/shop", None);
        let before = m.registry.track(&shop);
        let link = m.path("verbatim");
        std::os::unix::fs::symlink(&shop, &link).unwrap();
        let (root, spelled) = (shop.to_string_lossy(), link.to_string_lossy());
        m.store
            .transaction(|tx| {
                tx.execute(
                    "UPDATE workspace SET root = ?1, repo = 'repo' WHERE root = ?2",
                    rusqlite::params![spelled, root],
                )?;
                Ok(())
            })
            .unwrap();
        Breadcrumb {
            key: before.key.clone(),
            workspace: before.workspace.clone(),
            root: spelled.into_owned(),
        }
        .leave(&shop);

        assert_eq!(m.identify(&shop), before);
        let listed = m.registry.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].workspaces.len(), 1);
        assert_eq!(listed[0].workspaces[0].root, root);
    }

    /// As migration 11 leaves a checkout beta.9 recorded on Windows: its row
    /// under another spelling of its root, its repository not looked at.
    /// Listed before anything has looked the checkout up, it is listed under
    /// the root it has now, not the one it was recorded under.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_checkout_recorded_under_another_spelling_is_listed_under_its_root() {
        let m = Machine::new().await;
        let shop = m.app("real/shop", None);
        let link = m.path("verbatim");
        std::os::unix::fs::symlink(&shop, &link).unwrap();
        m.recorded_by_an_older_daemon("shop", "default", &link);

        let listed = m.registry.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].key, "shop");
        assert_eq!(listed[0].workspaces.len(), 1);
        assert_eq!(listed[0].workspaces[0].root, shop.to_string_lossy());
        assert_eq!(
            m.registry.workspaces("shop").unwrap()[0].root,
            shop.to_string_lossy()
        );
    }

    /// As migration 11 leaves a checkout beta.10 had already registered
    /// anew under its canonical root: two rows for the one place. The
    /// canonical root's is the one kept, and the other is not listed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_checkout_also_recorded_under_another_spelling_is_listed_once() {
        let m = Machine::new().await;
        let shop = m.app("real/shop", None);
        let now = m.registry.track(&shop);
        let link = m.path("verbatim");
        std::os::unix::fs::symlink(&shop, &link).unwrap();
        m.recorded_by_an_older_daemon("old-shop", "default", &link);

        let listed = m.registry.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].key, now.key);
        assert_eq!(listed[0].workspaces.len(), 1);
        assert_eq!(listed[0].workspaces[0].root, shop.to_string_lossy());
    }

    /// Listing looks a checkout migration 11 left up, and moves it to its
    /// root; that is not using it. It keeps the time it was last used at, and
    /// its place behind an app used since.
    #[cfg(unix)]
    #[tokio::test]
    async fn listing_a_checkout_recorded_under_another_spelling_is_not_using_it() {
        let m = Machine::new().await;
        let shop = m.app("real/shop", None);
        let link = m.path("verbatim");
        std::os::unix::fs::symlink(&shop, &link).unwrap();
        m.recorded_by_an_older_daemon("shop", "default", &link);
        m.store
            .transaction(|tx| {
                tx.execute(
                    "UPDATE workspace SET last_seen_at = '2026-01-01 00:00:00'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let work = m.app("src/work", None);
        m.registry.track(&work);

        let listed = m.registry.list().unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|app| app.key.as_str())
                .collect::<Vec<_>>(),
            ["work", "shop"]
        );
        assert_eq!(listed[1].workspaces[0].root, shop.to_string_lossy());
        assert_eq!(listed[1].workspaces[0].last_seen_at, "2026-01-01 00:00:00");
    }

    #[tokio::test]
    async fn an_older_daemons_record_under_another_spelling_of_the_root_is_found() {
        let m = Machine::new().await;
        let notes = m.app("notes", None);
        // It recorded the path as a client gave it: with a trailing
        // separator, and on Windows with `/` for `\`. The same path to
        // `Path`, but not the same string.
        let mut spelled = format!("{}/", notes.to_string_lossy());
        if cfg!(windows) {
            spelled = spelled.replace('\\', "/");
        }
        let spelled = PathBuf::from(spelled);
        assert_eq!(spelled, notes);
        m.recorded_by_an_older_daemon("notes", "feature", &spelled);

        let identity = m.identify(&notes);
        assert_eq!(identity.key, "notes");
        assert_eq!(identity.workspace, "feature");
        // One checkout, recorded under its canonical root now.
        let listed = m.registry.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].workspaces.len(), 1);
        assert_eq!(listed[0].workspaces[0].root, notes.to_string_lossy());
    }

    /// `root` as migration 11 leaves a root beta.9 recorded on Windows,
    /// `\\?\C:\...`; elsewhere, with a trailing separator, which is
    /// another spelling of it too.
    fn verbatim(root: &Path) -> PathBuf {
        let root = root.to_string_lossy();
        PathBuf::from(if cfg!(windows) {
            format!(r"\\?\{root}")
        } else {
            format!("{root}/")
        })
    }

    /// A checkout migration 11 left, named by its reference before anything
    /// has listed it, is found under the root it has now: forgetting it by
    /// that root, as the API does, forgets it.
    #[tokio::test]
    async fn a_checkout_recorded_under_another_spelling_is_found_under_its_root() {
        let m = Machine::new().await;
        let shop = m.app("shop", None);
        m.recorded_by_an_older_daemon("shop", "default", &verbatim(&shop));

        let found = m.registry.find("shop", "default").unwrap().unwrap();
        assert_eq!(found.root, shop.to_string_lossy());
        assert!(m.registry.forget(Path::new(&found.root)).unwrap());
        assert!(m.registry.list().unwrap().is_empty());
    }

    /// A checkout migration 11 left, forgotten by its root before anything
    /// has looked it up, is forgotten.
    #[tokio::test]
    async fn a_checkout_recorded_under_another_spelling_is_forgotten_by_its_root() {
        let m = Machine::new().await;
        let shop = m.app("shop", None);
        m.recorded_by_an_older_daemon("shop", "default", &verbatim(&shop));

        assert!(m.registry.forget(&shop).unwrap());
        assert!(m.registry.list().unwrap().is_empty());
    }

    /// Recorded under its root and two other spellings of it, a checkout is
    /// forgotten under all three: one left would be moved back to its root by
    /// the next listing.
    #[tokio::test]
    async fn forgetting_a_checkout_forgets_every_spelling_it_is_recorded_under() {
        let m = Machine::new().await;
        let shop = m.app("shop", None);
        m.registry.track(&shop);
        let spelled = verbatim(&shop).to_string_lossy().into_owned();
        // A second spelling: on Windows `/` for `\`, elsewhere a doubled
        // trailing separator.
        let again = if cfg!(windows) {
            format!("{}/", shop.to_string_lossy()).replace('\\', "/")
        } else {
            format!("{spelled}/")
        };
        m.recorded_by_an_older_daemon("old-shop", "default", Path::new(&spelled));
        m.recorded_by_an_older_daemon("older-shop", "default", Path::new(&again));

        assert!(m.registry.forget(&shop).unwrap());
        assert!(m.registry.list().unwrap().is_empty());
    }

    /// A checkout migration 11 left whose directory is gone is dropped when
    /// it is looked up by its reference, as listing drops it, rather than
    /// being looked for on disk again on every lookup.
    #[tokio::test]
    async fn a_checkout_recorded_under_another_spelling_that_is_gone_is_dropped_when_found() {
        let m = Machine::new().await;
        let shop = m.app("shop", None);
        m.recorded_by_an_older_daemon("shop", "default", &verbatim(&shop));
        std::fs::remove_dir_all(&shop).unwrap();

        assert_eq!(m.registry.find("shop", "default").unwrap(), None);
        let rows: i64 = m
            .store
            .query(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM workspace", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(rows, 0);
    }

    /// Looked up from an async task on a multi-threaded runtime, as the API
    /// does, a checkout that has to be settled first is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_checkout_recorded_under_another_spelling_is_found_from_an_async_task() {
        let m = Machine::new().await;
        let shop = m.app("shop", None);
        m.recorded_by_an_older_daemon("shop", "default", &verbatim(&shop));

        let registry = Arc::new(AppRegistry::new(m.store.clone()));
        let found = tokio::spawn(async move { registry.find("shop", "default") })
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(found.root, shop.to_string_lossy());
    }
}
