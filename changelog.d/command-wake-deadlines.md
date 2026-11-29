---
kind: fix
surfaces: []
issues: []
---
Detail: Display commands stop waiting for `stderr` at the command deadline if a child process keeps the pipe open.
If Dormant gets a new `blank` or `wake` request during an availability check, the older request stops before it calls the controller.
