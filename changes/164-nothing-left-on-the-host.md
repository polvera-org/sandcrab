---
section: Security
---
Docker: nothing a program writes in `/run/sandcrab` stays on the host after its sandbox is destroyed. With the `tcp`
transport the folder is read-only inside, and the host deletes the auth token before the sandbox is handed out. With
the `unix` transport, destroy also removes folders a program locked or nested very deep, and a server that is neither
root nor the sandbox's user is now refused: set `SANDCRAB_DOCKER_TRANSPORT=tcp` for it. `sandcrab server` gets the
settings `[limits] max_vcpu` (8) and `max_memory_mb` (16384), which also hold for what a template asks for.
