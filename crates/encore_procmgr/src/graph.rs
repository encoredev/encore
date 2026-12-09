//! Dependency-graph reasoning: which units to bring up (and in what order) to
//! start a given unit, the reverse for stopping, and validation that the graph
//! is well-formed.
//!
//! Two kinds of edges feed ordering:
//! - `requires`: pulls the target in *and* orders it before the dependent.
//! - `after`: ordering only — never pulls a unit in, ignored if absent.
//!
//! So the set of units a start touches is the transitive closure of `requires`;
//! within that set, both `requires` and `after` edges constrain the order.

use std::collections::{BTreeMap, BTreeSet};

use crate::error::ManagerError;
use crate::unit::{Unit, UnitName};

/// A forward/reverse adjacency view of the `requires`/`after` ordering edges.
/// `forward[a]` holds the units `a` must come after; `reverse[a]` holds the
/// units that must come after `a`. Edges to unknown units are dropped.
pub struct UnitGraph {
    pub forward: BTreeMap<UnitName, BTreeSet<UnitName>>,
    pub reverse: BTreeMap<UnitName, BTreeSet<UnitName>>,
}

impl UnitGraph {
    pub fn build(units: &BTreeMap<UnitName, Unit>) -> Self {
        let mut forward: BTreeMap<UnitName, BTreeSet<UnitName>> = BTreeMap::new();
        let mut reverse: BTreeMap<UnitName, BTreeSet<UnitName>> = BTreeMap::new();
        for name in units.keys() {
            forward.entry(name.clone()).or_default();
            reverse.entry(name.clone()).or_default();
        }
        for (name, unit) in units {
            for dep in ordering_edges(unit) {
                if units.contains_key(dep) {
                    forward.get_mut(name).unwrap().insert(dep.clone());
                    reverse.get_mut(dep).unwrap().insert(name.clone());
                }
            }
        }
        UnitGraph { forward, reverse }
    }
}

/// The ordering edges out of a unit: everything it must start after.
fn ordering_edges(unit: &Unit) -> impl Iterator<Item = &UnitName> {
    unit.dependencies
        .requires
        .iter()
        .chain(unit.dependencies.after.iter())
}

/// Validate that the configuration is internally consistent: no unit's name
/// could be taken for one of another unit's instances, every `requires`
/// target exists, and the `requires`/`after` graph is acyclic.
pub fn validate_units(units: &BTreeMap<UnitName, Unit>) -> Result<(), ManagerError> {
    for (name, unit) in units {
        if name.as_str().contains(crate::process_logs::INSTANCE_MARK) {
            return Err(ManagerError::InvalidUnitName(name.clone()));
        }
        for dep in &unit.dependencies.requires {
            if !units.contains_key(dep) {
                return Err(ManagerError::MissingDependency {
                    unit: name.clone(),
                    dependency: dep.clone(),
                });
            }
        }
    }
    validate_no_cycles(units)
}

/// Check that the `requires`/`after` ordering graph over all units is acyclic.
pub fn validate_no_cycles(units: &BTreeMap<UnitName, Unit>) -> Result<(), ManagerError> {
    let all: BTreeSet<UnitName> = units.keys().cloned().collect();
    topo_sort(&all, units)?;
    Ok(())
}

/// Return the units that must be started to start `name`, in dependency-first
/// order (so each unit appears after everything it depends on, with `name`
/// last).
///
/// The set is the transitive closure of `requires` from `name`; `after` only
/// influences the order *within* that set. Fails if `name` or a required
/// dependency is unknown, or if a cycle is detected.
pub fn resolve_start_order(
    units: &BTreeMap<UnitName, Unit>,
    name: &UnitName,
) -> Result<Vec<UnitName>, ManagerError> {
    if !units.contains_key(name) {
        return Err(ManagerError::UnknownUnit(name.clone()));
    }

    // Pull-in set: transitive closure of `requires`, validating existence.
    let mut set: BTreeSet<UnitName> = BTreeSet::new();
    let mut stack = vec![name.clone()];
    while let Some(u) = stack.pop() {
        if !set.insert(u.clone()) {
            continue;
        }
        let unit = units
            .get(&u)
            .ok_or_else(|| ManagerError::UnknownUnit(u.clone()))?;
        for dep in &unit.dependencies.requires {
            if !units.contains_key(dep) {
                return Err(ManagerError::MissingDependency {
                    unit: u.clone(),
                    dependency: dep.clone(),
                });
            }
            stack.push(dep.clone());
        }
    }

    topo_sort(&set, units)
}

/// Return the units that must be stopped to stop `name`, in reverse-dependency
/// order (dependents first, `name` last).
///
/// The set is `name` plus every unit that transitively `requires` it; an
/// inactive unit in that set is harmless — stopping it is a no-op.
pub fn resolve_stop_order(units: &BTreeMap<UnitName, Unit>, name: &UnitName) -> Vec<UnitName> {
    if !units.contains_key(name) {
        return vec![name.clone()];
    }

    // Closure over reverse-`requires`: everything that (transitively) requires
    // `name`.
    let graph = UnitGraph::build(units);
    let mut set: BTreeSet<UnitName> = BTreeSet::new();
    let mut stack = vec![name.clone()];
    while let Some(u) = stack.pop() {
        if !set.insert(u.clone()) {
            continue;
        }
        if let Some(dependents) = graph.reverse.get(&u) {
            for dependent in dependents {
                // Only `requires` (not `after`) forces a dependent down with us.
                if units
                    .get(dependent)
                    .is_some_and(|d| d.dependencies.requires.contains(&u))
                {
                    stack.push(dependent.clone());
                }
            }
        }
    }

    // Dependency-first order, then reversed → dependents first.
    let mut order = topo_sort(&set, units).unwrap_or_else(|_| set.into_iter().collect());
    order.reverse();
    order
}

/// A global stop order over *all* units: dependency-first, then reversed, so
/// dependents are stopped before the units they depend on. Used to bring the
/// whole manager down. Falls back to an arbitrary order if a cycle is present
/// (validation should have rejected that already).
pub fn shutdown_order(units: &BTreeMap<UnitName, Unit>) -> Vec<UnitName> {
    let all: BTreeSet<UnitName> = units.keys().cloned().collect();
    let mut order = topo_sort(&all, units).unwrap_or_else(|_| units.keys().cloned().collect());
    order.reverse();
    order
}

/// [`shutdown_order`] grouped into waves that can stop together: every unit in
/// a wave has all of its dependents in earlier waves, and none of the units in
/// one wave depend on each other.
///
/// Stopping a wave at once, rather than unit by unit, is what lets independent
/// units drain in parallel: each gets its whole stop timeout at the same time,
/// instead of waiting for the ones before it. Falls back to one unit per wave
/// if a cycle is present (validation should have rejected that already).
pub fn shutdown_waves(units: &BTreeMap<UnitName, Unit>) -> Vec<Vec<UnitName>> {
    let order = shutdown_order(units);
    let graph = UnitGraph::build(units);

    // A unit's wave is one past its latest dependent's. Dependents come first
    // in `order`, so each unit's are already placed when it is reached.
    let mut wave_of: BTreeMap<&UnitName, usize> = BTreeMap::new();
    for name in &order {
        let wave = graph.reverse[name]
            .iter()
            .map(|dependent| wave_of.get(dependent).map_or(0, |w| w + 1))
            .max()
            .unwrap_or(0);
        wave_of.insert(name, wave);
    }
    // A cycle leaves some unit's dependent unplaced; don't guess at its wave.
    if graph.reverse.iter().any(|(name, dependents)| {
        dependents
            .iter()
            .any(|dependent| wave_of[dependent] >= wave_of[name])
    }) {
        return order.into_iter().map(|name| vec![name]).collect();
    }

    let mut waves: Vec<Vec<UnitName>> = Vec::new();
    for name in &order {
        let wave = wave_of[name];
        if waves.len() <= wave {
            waves.resize_with(wave + 1, Vec::new);
        }
        waves[wave].push(name.clone());
    }
    waves
}

/// Vertex state for the cycle-detecting depth-first topological sort.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    Unvisited,
    OnStack,
    Done,
}

/// Topologically sort `set` (a subset of `units`) by `requires`/`after` edges
/// restricted to `set`, dependency-first. Returns [`ManagerError::DependencyCycle`]
/// if a back-edge is found.
fn topo_sort(
    set: &BTreeSet<UnitName>,
    units: &BTreeMap<UnitName, Unit>,
) -> Result<Vec<UnitName>, ManagerError> {
    let mut marks: BTreeMap<&UnitName, Mark> = set.iter().map(|n| (n, Mark::Unvisited)).collect();
    let mut order: Vec<UnitName> = Vec::with_capacity(set.len());

    for start in set {
        visit(start, set, units, &mut marks, &mut order)?;
    }
    Ok(order)
}

fn visit<'a>(
    node: &'a UnitName,
    set: &'a BTreeSet<UnitName>,
    units: &'a BTreeMap<UnitName, Unit>,
    marks: &mut BTreeMap<&'a UnitName, Mark>,
    order: &mut Vec<UnitName>,
) -> Result<(), ManagerError> {
    match marks.get(node).copied() {
        Some(Mark::Done) | None => return Ok(()),
        Some(Mark::OnStack) => return Err(ManagerError::DependencyCycle(node.clone())),
        Some(Mark::Unvisited) => {}
    }
    marks.insert(node, Mark::OnStack);

    if let Some(unit) = units.get(node) {
        for dep in ordering_edges(unit) {
            // Find the canonical key in `set` so the borrow lives long enough.
            if let Some(dep_key) = set.get(dep) {
                visit(dep_key, set, units, marks, order)?;
            }
        }
    }

    marks.insert(node, Mark::Done);
    order.push(node.clone());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unit::CommandSpec;

    /// Build a unit named `name` with the given `requires` and `after` edges.
    fn unit(name: &str, requires: &[&str], after: &[&str]) -> Unit {
        let mut u = Unit::new(name, CommandSpec::new("true", Vec::<String>::new()));
        u.dependencies.requires = requires.iter().map(|s| UnitName::new(*s)).collect();
        u.dependencies.after = after.iter().map(|s| UnitName::new(*s)).collect();
        u
    }

    fn units(list: Vec<Unit>) -> BTreeMap<UnitName, Unit> {
        list.into_iter().map(|u| (u.name.clone(), u)).collect()
    }

    /// Index of `name` in an ordering, for asserting relative order.
    fn pos(order: &[UnitName], name: &str) -> usize {
        order
            .iter()
            .position(|n| n.as_str() == name)
            .expect("present")
    }

    #[test]
    fn start_order_is_dependencies_first() {
        // api requires database and cache; both should precede api.
        let map = units(vec![
            unit("database", &[], &[]),
            unit("cache", &[], &[]),
            unit("api", &["database", "cache"], &[]),
        ]);
        let order = resolve_start_order(&map, &UnitName::new("api")).unwrap();
        assert_eq!(order.len(), 3);
        assert!(pos(&order, "database") < pos(&order, "api"));
        assert!(pos(&order, "cache") < pos(&order, "api"));
        assert_eq!(order.last().unwrap().as_str(), "api");
    }

    #[test]
    fn start_order_pulls_in_transitive_requires_only() {
        // api requires database; database requires disk. `after` does not pull in.
        let map = units(vec![
            unit("disk", &[], &[]),
            unit("database", &["disk"], &[]),
            unit("metrics", &[], &[]),
            unit("api", &["database"], &["metrics"]),
        ]);
        let order = resolve_start_order(&map, &UnitName::new("api")).unwrap();
        // metrics is only an `after` dep, so it is not pulled in.
        assert!(!order.iter().any(|n| n.as_str() == "metrics"));
        assert!(pos(&order, "disk") < pos(&order, "database"));
        assert!(pos(&order, "database") < pos(&order, "api"));
    }

    #[test]
    fn after_orders_when_both_are_pulled_in() {
        // Both database and api are required by web; `after` orders database first.
        let map = units(vec![
            unit("database", &[], &[]),
            unit("api", &["database"], &["database"]),
            unit("web", &["api", "database"], &[]),
        ]);
        let order = resolve_start_order(&map, &UnitName::new("web")).unwrap();
        assert!(pos(&order, "database") < pos(&order, "api"));
        assert!(pos(&order, "api") < pos(&order, "web"));
    }

    #[test]
    fn stop_order_is_dependents_first() {
        let map = units(vec![
            unit("database", &[], &[]),
            unit("api", &["database"], &[]),
        ]);
        // Stopping database must stop api (its dependent) first.
        let order = resolve_stop_order(&map, &UnitName::new("database"));
        assert_eq!(order.len(), 2);
        assert!(pos(&order, "api") < pos(&order, "database"));
    }

    #[test]
    fn missing_required_dependency_is_rejected() {
        let map = units(vec![unit("api", &["database"], &[])]);
        let err = resolve_start_order(&map, &UnitName::new("api")).unwrap_err();
        assert!(matches!(err, ManagerError::MissingDependency { .. }));
        assert!(validate_units(&map).is_err());
    }

    #[test]
    fn a_name_that_could_be_an_instances_is_rejected() {
        let map = units(vec![unit("svc", &[], &[]), unit("svc#1", &[], &[])]);
        let err = validate_units(&map).unwrap_err();
        assert!(matches!(err, ManagerError::InvalidUnitName(name) if name.as_str() == "svc#1"));
    }

    #[test]
    fn cycle_is_detected() {
        let map = units(vec![unit("a", &["b"], &[]), unit("b", &["a"], &[])]);
        assert!(matches!(
            validate_no_cycles(&map),
            Err(ManagerError::DependencyCycle(_))
        ));
    }

    #[test]
    fn unknown_unit_is_rejected() {
        let map = units(vec![unit("a", &[], &[])]);
        let err = resolve_start_order(&map, &UnitName::new("ghost")).unwrap_err();
        assert!(matches!(err, ManagerError::UnknownUnit(_)));
    }

    fn names(waves: Vec<Vec<UnitName>>) -> Vec<Vec<String>> {
        waves
            .into_iter()
            .map(|wave| {
                let mut wave: Vec<String> = wave.into_iter().map(|n| n.0).collect();
                wave.sort();
                wave
            })
            .collect()
    }

    #[test]
    fn independent_units_stop_in_one_wave_before_what_they_depend_on() {
        // Two services after a gateway, which is after a collector.
        let map = units(vec![
            unit("collector", &[], &[]),
            unit("gateway", &[], &["collector"]),
            unit("users", &[], &["gateway", "collector"]),
            unit("billing", &[], &["gateway", "collector"]),
        ]);
        assert_eq!(
            names(shutdown_waves(&map)),
            [vec!["billing", "users"], vec!["gateway"], vec!["collector"]]
        );
    }

    #[test]
    fn a_unit_waits_for_its_slowest_chain_of_dependents() {
        // `db` is needed directly by `api` and through `cache` by `web`.
        let map = units(vec![
            unit("db", &[], &[]),
            unit("cache", &["db"], &[]),
            unit("api", &["db"], &[]),
            unit("web", &["cache"], &[]),
        ]);
        assert_eq!(
            names(shutdown_waves(&map)),
            [vec!["api", "web"], vec!["cache"], vec!["db"]]
        );
    }

    #[test]
    fn unrelated_units_share_the_first_wave() {
        let map = units(vec![unit("a", &[], &[]), unit("b", &[], &[])]);
        assert_eq!(names(shutdown_waves(&map)), [vec!["a", "b"]]);
    }
}
