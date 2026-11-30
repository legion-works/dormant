---
kind: fix
surfaces: []
issues: []
---
Detail: The web UI uses the listener port to check the `Origin` header, also when the system gives it a port.
A `blank` request stops a pending wake from probing more display controllers.
The emergency wake IPC message says that IPC works on Unix and Windows.
