---
section: Breaking changes (upgrade notes)
---
On a Mac, `sandcrab libkrun install` downloads the pinned libkrun 1.19.8 and libkrunfw 5.6.4 itself, so it works
although Homebrew has moved to newer versions. It needs `brew install molten-vk libepoxy` and no longer
`brew install libkrun libkrunfw`. Libraries installed by an earlier release are refused: run
`sandcrab libkrun install` once after upgrading.
