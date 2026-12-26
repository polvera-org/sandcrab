---
section: SDK
---
`sandcrab_sdk::server_client` is a Rust client of `sandcrab server`: create, list and destroy sandboxes, and run a
process with its stdin and output as byte streams. `ssh` and `rsync` reach a sandbox through such a process, with no
port ([docs/server.md](docs/server.md#ssh-into-a-sandbox)); the `general` template now has `openssh-server` and `rsync`.
