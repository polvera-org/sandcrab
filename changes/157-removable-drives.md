---
section: Backends
issues: [157]
---
Docker: a folder on a removable drive (`/run/media/<user>/<drive>/<folder>`) can be the guest path of a host mount.
Everything else below `/run` is still refused, the drive itself too.
