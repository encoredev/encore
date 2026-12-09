//! The migration orchestrator.

use crate::NIL_VERSION;
use crate::database::Database;
use crate::error::MigrateError;
use crate::source::{Direction, Source};

/// How a migration's SQL and its recorded version are kept in sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// golang-migrate's protocol: mark `dirty=true`, run, mark `dirty=false`.
    /// A crash mid-migration leaves the row dirty until [`Migrator::force`].
    #[default]
    Dirty,
    /// Run the migration and bump the version in one implicit transaction,
    /// skipping the `dirty` flag. Requires transaction-safe migrations.
    Atomic,
}

/// A single migration step to apply.
struct Step {
    /// The migration's own version.
    version: u64,
    /// Whether to apply the `up` or `down` body.
    direction: Direction,
    /// The version to record once this step succeeds.
    target: i64,
}

/// Drives migrations from a [`Source`] against a [`Database`].
pub struct Migrator {
    source: Box<dyn Source>,
    db: Box<dyn Database>,
    mode: Mode,
}

impl Migrator {
    /// Creates a migrator in the default [`Mode::Dirty`].
    pub fn new(source: Box<dyn Source>, db: Box<dyn Database>) -> Self {
        Self {
            source,
            db,
            mode: Mode::Dirty,
        }
    }

    /// Sets the migration [`Mode`].
    pub fn with_mode(mut self, mode: Mode) -> Self {
        self.mode = mode;
        self
    }

    /// Applies every pending `up` migration.
    pub async fn up(&self) -> Result<(), MigrateError> {
        let current = self.prepare().await?;
        let steps = self
            .versions()
            .into_iter()
            .filter(|&v| (v as i64) > current)
            .map(|v| Step {
                version: v,
                direction: Direction::Up,
                target: v as i64,
            })
            .collect();
        self.run_steps(steps).await
    }

    /// Reverts every applied migration, returning to the base state.
    pub async fn down(&self) -> Result<(), MigrateError> {
        let current = self.prepare().await?;
        let steps = self.down_steps(current, NIL_VERSION);
        self.run_steps(steps).await
    }

    /// Applies `n` migrations up (`n > 0`) or reverts `|n|` down (`n < 0`).
    pub async fn steps(&self, n: i64) -> Result<(), MigrateError> {
        let current = self.prepare().await?;
        let steps = match n.signum() {
            1 => self
                .versions()
                .into_iter()
                .filter(|&v| (v as i64) > current)
                .take(n as usize)
                .map(|v| Step {
                    version: v,
                    direction: Direction::Up,
                    target: v as i64,
                })
                .collect(),
            -1 => {
                let mut steps = self.down_steps(current, NIL_VERSION);
                steps.truncate(n.unsigned_abs() as usize);
                steps
            }
            _ => return Err(MigrateError::NoChange),
        };
        self.run_steps(steps).await
    }

    /// Migrates up or down so the recorded version becomes `target`.
    pub async fn migrate(&self, target: u64) -> Result<(), MigrateError> {
        let current = self.prepare().await?;
        let target = target as i64;
        let steps = if target > current {
            self.versions()
                .into_iter()
                .filter(|&v| (v as i64) > current && (v as i64) <= target)
                .map(|v| Step {
                    version: v,
                    direction: Direction::Up,
                    target: v as i64,
                })
                .collect()
        } else if target < current {
            self.down_steps(current, target)
        } else {
            Vec::new()
        };
        self.run_steps(steps).await
    }

    /// Forces the recorded version to `version` and clears the dirty flag,
    /// without running any migration SQL. Use this to recover from a dirty state.
    pub async fn force(&self, version: i64) -> Result<(), MigrateError> {
        self.db.ensure_version_table().await?;
        self.db.set_version(version, false).await?;
        Ok(())
    }

    /// Reports the current version (`None` at the base) and dirty flag.
    pub async fn version(&self) -> Result<(Option<u64>, bool), MigrateError> {
        self.db.ensure_version_table().await?;
        let (version, dirty) = self.db.version().await?;
        let version = (version >= 0).then_some(version as u64);
        Ok((version, dirty))
    }

    /// The newest version the source has, or `None` when it has none.
    pub fn latest(&self) -> Option<u64> {
        self.versions().last().copied()
    }

    /// Ensures the version table exists and returns the current version,
    /// refusing to proceed while the database is dirty.
    async fn prepare(&self) -> Result<i64, MigrateError> {
        self.db.ensure_version_table().await?;
        let (current, dirty) = self.db.version().await?;
        if dirty {
            return Err(MigrateError::Dirty { version: current });
        }
        Ok(current)
    }

    /// All source versions in ascending order.
    fn versions(&self) -> Vec<u64> {
        let mut out = Vec::new();
        let mut next = self.source.first();
        while let Some(v) = next {
            out.push(v);
            next = self.source.next(v);
        }
        out
    }

    /// `down` steps to roll back every applied version greater than `floor`,
    /// highest-first. Each step records the previous source version (or
    /// [`NIL_VERSION`]) so the run lands exactly on `floor`.
    fn down_steps(&self, current: i64, floor: i64) -> Vec<Step> {
        let mut steps = Vec::new();
        for v in self.versions().into_iter().rev() {
            let v_i = v as i64;
            if v_i > floor && v_i <= current {
                let target = self.source.prev(v).map_or(NIL_VERSION, |p| p as i64);
                steps.push(Step {
                    version: v,
                    direction: Direction::Down,
                    target,
                });
            }
        }
        steps
    }

    /// Locks the database, applies every step, then always unlocks.
    async fn run_steps(&self, steps: Vec<Step>) -> Result<(), MigrateError> {
        if steps.is_empty() {
            return Err(MigrateError::NoChange);
        }

        self.db.lock().await?;
        let result = self.apply_all(&steps).await;
        let unlock = self.db.unlock().await;

        // Surface a migration failure first; otherwise report any unlock error.
        result?;
        unlock?;
        Ok(())
    }

    /// Applies each step in order using the configured [`Mode`].
    async fn apply_all(&self, steps: &[Step]) -> Result<(), MigrateError> {
        for step in steps {
            let content = match step.direction {
                Direction::Up => self.source.read_up(step.version).await?,
                Direction::Down => self.source.read_down(step.version).await?,
            };
            tracing::info!(
                version = step.version,
                direction = %step.direction,
                identifier = %content.identifier,
                "applying migration",
            );

            match self.mode {
                Mode::Atomic => {
                    self.db.apply_atomic(&content.sql, step.target).await?;
                }
                Mode::Dirty => {
                    self.db.set_version(step.target, true).await?;
                    self.db.run(&content.sql).await?;
                    self.db.set_version(step.target, false).await?;
                }
            }
        }
        Ok(())
    }
}
