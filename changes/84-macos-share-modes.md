---
section: Fixed
issues: [84]
---
On macOS, destroying a libkrun sandbox sets owner-only host permissions (`0700` for
executables, else `0600`) on newly created files in writable LinuxComplete shares, so scripts made
executable in the guest run on the Mac.
