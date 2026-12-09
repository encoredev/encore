# Process Supervision

How a set of long-running processes and resources is started, kept up, stopped
and replaced, in dependency order, by one process manager.

## Language

**Unit**:
A name and a definition: what to run, how to tell it is ready, what it depends
on, and what to do when it ends. It does not run itself; its instances do.
_Avoid_: service (an Encore service is one kind of unit), job.

**Definition**:
A unit's configuration as the manager holds it now. An instance keeps the
definition it was started from, whatever the definition becomes later.
_Avoid_: config (the whole set of definitions), spec.

**Instance**:
One start of a unit, from being started until it is down: its state, its
process, its readiness and its exit. An automatic restart is a new process of
the same instance.
_Avoid_: invocation (systemd's word, one per restart), incarnation (one spawn
of a process), generation (a configuration's version).

**Current instance**:
A unit's newest instance that is not stopping: the one a start of the unit
joins, and whose state is the unit's.

**Exclusive unit**:
A unit with at most one instance up or on its way down. A start waits for one
that is stopping. The default.
_Avoid_: singleton.

**Retire**:
To drop a unit from the configuration and stop its instances in the
background. Nothing can wait for them or start the unit again.

**Ready**:
What an instance is once its readiness check passes: it serves where its
probe connects or, for one that serves nothing, it has stayed up for its
probe's duration. Its start resolves then, and its dependents may start.
_Avoid_: up (an instance is up from being spawned), healthy.
