---
section: Security
---
Docker: nothing a program writes in `/run/sandcrab` stays on the host after its sandbox is destroyed. With the `tcp`
transport the folder is read-only inside, and the host deletes the auth token before the sandbox is handed out. With
the `unix` transport, destroy also removes folders a program locked or nested very deep. `sandcrab server` gets the
settings `[limits] max_vcpu` (8) and `max_memory_mb` (16384), which also hold for what a template asks for.
**Breaking:** two kinds of create that worked before now fail. With the `unix` transport (the default on Linux), a
server or SDK program that is neither root nor the sandbox's user is refused, also when they share a group: set
`SANDCRAB_DOCKER_TRANSPORT=tcp` for it. And `sandcrab server` refuses a template that itself asks for more than 8 CPUs
or 16384 MB, in its self-test too: raise the two settings for it.
