---
section: Fixed
issues: [156]
---
Docker: the first cleanup after a kill removes a sandbox whose network guard was still there. Before, it removed only
the guard and its relay, and failed on macOS because the socket volume was in use; the next cleanup removed the rest.
