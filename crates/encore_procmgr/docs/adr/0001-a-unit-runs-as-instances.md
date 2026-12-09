# A unit runs as instances, which may overlap

A unit is a name and a definition; what runs is an **instance** of it. Each
instance is one start of the unit, from the start until it is down. It keeps
the definition it was started from, its own state, process, readiness probe and
exit. Every event about it carries its id. Units are **exclusive** by default:
at most one instance is up or on its way down, and a start waits for one that
is stopping. That is systemd's model, and what a unit holding a fixed port or a
data directory needs. A unit that is not exclusive lets its instances overlap:
a new one starts beside one that is running, or while one is stopping, and a
change to its definition applies to the next instance only.

**Why:** the daemon replaces a service's build without downtime. The new build
comes up beside the one serving, takes over, and the old one stops in its own
time. procmgr kept a unit's runtime state under its name, so the run named each
build as a unit of its own (`users@3`) and retired the old name. A name used
again while the unit that had it was still stopping corrupted the bookkeeping.
The old stop's end removed the new unit's runtime, leaving processes nobody
tracked, a lost rebuild, and an `encore stop` that never returned. An instance
id makes "which run of this unit" explicit at every layer, in procmgr and in
its callers, instead of encoding it in names.

**The decisions:**

- *Instance ids are unique per manager, and a caller can take one up front*
  (`Manager::instance_id`). A caller that tracks its instances, such as the run
  recording which port a build listens on, then knows the id before any event
  about it arrives.
- *Unit-level operations keep their meaning.* `start` joins the unit's current
  instance (its newest that is not stopping) or starts one. `stop`, `restart`
  and `retire` act on all of the unit's instances. `status` reports the current
  instance and lists the others. The supervisor and the run's infrastructure
  units use only these, and are exclusive, so nothing changes for them.
- *Instance-level operations are for units that are not exclusive.*
  `start_instance` brings up a new instance beside any others, under the id
  the caller gives. `stop_instance` stops one instance and nothing else: a
  unit's dependents depend on the unit, which another instance still serves.
  An id can be stopped before its start has arrived, as when the caller starts
  it off-task; the start is then refused, so nothing runs that nobody would
  stop.
- *A definition change does not touch a running instance of a unit that is not
  exclusive.* Its caller replaces instances itself. An exclusive unit is still
  restarted or reloaded when its running definition changes, since nothing else
  would apply the change.
- *An automatic restart stays within the instance.* It is a new process of the
  same instance, unlike systemd's new invocation per restart, so the restart
  count, the backoff, and the starts waiting on the instance carry across it.
- *An instance of a unit that is not exclusive writes a process log file of its
  own* (`<unit>#<id>`), so the output of two overlapping instances is not
  interleaved in one file. An exclusive unit keeps one file for all its
  instances, as before.

**Considered alternatives:** A fresh unit name per build, the interim fix:
it works only while every caller keeps a name from being used twice, and it
churns the configuration with a unit per build. systemd's model, one
invocation at a time: it has no answer for starting a new build beside the old
one, which systemd leaves to socket activation.
