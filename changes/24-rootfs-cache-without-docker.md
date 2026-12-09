---
section: Rootfs (libkrun, Firecracker)
issues: [24]
---
A pinned template's cached rootfs is keyed from the host-local pin: a cache hit runs no `docker`, so libkrun starts
with Docker quit. A miss still asks Docker for the image ID, checks it against the pin and builds.
