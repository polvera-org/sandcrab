---
section: sandcrab-agent (formerly crabagent)
---
At an idle prompt of the REPL, a second Ctrl-C in a row now quits (the first prints how to leave); before, only Ctrl-D
or `/exit` did, and Ctrl-C did nothing visible. Ctrl-C on a line with text only clears it and does not count. During a
turn Ctrl-C still interrupts the turn.
