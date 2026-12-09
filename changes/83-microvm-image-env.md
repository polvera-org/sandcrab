---
section: Fixed
issues: [83]
---
On libkrun and Firecracker, commands run with the image's `ENV` (`HOME=/home/sandcrab`, `XDG_*`, `PATH`, ...) and the
caller's env on top, as on Docker. `HOME` was the working directory, so caches and dotfiles (an npm cache, git config)
landed in the mounted project. The rootfs cache records the image's `ENV` now (pipeline version 3), so each template's
rootfs is rebuilt once after the upgrade, which needs Docker running.
