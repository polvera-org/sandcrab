---
section: Fixed
issues: [87]
---
On Vercel, commands run with the image's `ENV` (`HOME=/home/sandcrab`, `XDG_*`, `PATH`, ...) and the caller's env on
top, as on Docker, libkrun and Firecracker. `HOME` was the working directory, a synced mount, so caches and dotfiles
were copied back to the host. `templates/push-vercel.sh` now prints a `[vercel.images.<template>]` entry with `image`
and the image's `env`; an entry that is only the reference still works without the `ENV`, and `doctor` warns about it.
In upload mode the managed image's `ENV` is not read, so `doctor` asks for an `env` list with a `HOME` outside the
working directory. Push the template images again, or add `env` to their entries, to get the fix.
