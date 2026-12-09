---
section: Fixed
issues: [82]
---
Ctrl-C (or `SIGINT` sent to the process) interrupts the running turn in the `sandcrab-agent` REPL again, as `/help`
promises: the line editor had replaced the agent's `SIGINT` handler, so a long command ran to its end. One-shot `-p`
mode was not affected.
