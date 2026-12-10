---
section: Fixed
issues: [84]
---
On macOS, destroying a libkrun sandbox restores capped host permissions on newly created files
and directories in writable LinuxComplete shares, including executable scripts.
