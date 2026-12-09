---
section: sandcrab-agent (formerly crabagent)
issues: [70]
---
Session events are stored and can be replayed: a saved session writes every event as one JSON line to `<id>.events`
beside its journal (`0600`, created with the journal and never without it; a
resumed session continues the `seq` numbers), read back with `store::read_events`. Any number of readers can follow
a running session with `EngineHandle::subscribe(after_seq)` and each gets the same stream, in order, with no gap and
no duplicate, whenever it attaches; a slow reader loses nothing, memory holds only a bounded tail, and a reader
behind it reads the file back once, line by line.
