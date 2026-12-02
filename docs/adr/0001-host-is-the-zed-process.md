# The Host is the Zed process, not a separate daemon

**Paired Devices** control **Threads** run by the Zed process itself. While at least one Paired Device exists, closing the last window doesn't quit Zed, so Threads keep running with no windows open. Threads still stop when Zed quits, crashes or restarts for an update. We chose this over a separate daemon that owns Threads, because a running Thread needs a live `Project`: buffers, language servers, terminals and the record of edits behind the review view. A daemon would therefore be a second, headless Zed, in effect `remote_server` with the whole agent stack moved into it. The IDE would then need a Thread-sync protocol that doesn't exist, and would have to open local projects through the daemon. The agent crates change upstream more than any others, so that split would conflict with most upstream picks.

## Considered Options

- **A separate daemon that owns Projects, Threads and their databases**, with the IDE and the phone both as its clients. Threads would survive the IDE quitting, crashing or updating. T3 Code (`t3 up`) and Orca (`orca serve`) offer this, but only as an opt-in on top of a server that runs inside the desktop app.

## Consequences

- The API that Paired Devices use is the seam. A daemon can replace the in-process Host later without changing the phone app.
- Threads in SSH, WSL and Docker projects already live in the Zed process, so Paired Devices get them without extra work.
