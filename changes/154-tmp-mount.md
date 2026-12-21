---
section: SDK
issues: [154]
---
A host folder can be mounted at `/tmp` with an explicit `guest_path`, so that `/tmp` can outlive a sandbox. On the
Docker backend the mount replaces the `/tmp` tmpfs, and `tmp_exec` and `tmp_size_mb` with it. libkrun still
refuses it.
